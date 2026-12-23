//! Pacing a run by its account's five-hour windows (ADR 32, step 3). A run on an account with usage limits reads how
//! fast its sessions spend back from the quota gauges the runtime's `metrics` exports and from Claude Code's
//! own cost counter, through the deployment's Prometheus-compatible query API (`telemetry.metricsQuery`), and starts
//! sessions only as fast as the window has room for. A run on an endpoint has no windows: it fills its slots.
//!
//! How much of the window a dollar of spend takes, and how much the account's use outside sloppod takes, is fitted
//! from the account's past days ([`fit`]); a session's rate is then what the run's own sessions spend. Until the fit
//! has enough to go by, the rate is the account's whole rise over the time its run's slots were held ([`rate`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::Run;
use crate::AppState;
use crate::credentials::ENDPOINT;
use crate::telemetry::TEMPORALITY;

/// How long a five-hour window lasts.
pub const WINDOW: Duration = Duration::hours(5);

/// How far back the rate is measured.
const MEASURED_OVER: Duration = Duration::minutes(20);

/// The least span of readings a rate is measured over: less is too noisy to pace by.
pub(super) const LEAST_MEASURED: Duration = Duration::minutes(10);

/// How long a run waits after adding a session before adding another.
const ADD_EVERY: Duration = Duration::minutes(10);

/// How many sessions a run has going at most while it has no rate yet.
const UNMEASURED_MOST: i64 = 2;

/// The window boundaries offered as ends, at most.
const BOUNDARIES_OFFERED: usize = 12;

/// How far back an account's spend is fitted to its five-hour window's rise.
pub(super) const FITTED_OVER: Duration = Duration::days(3);

/// The least span of the intervals the fit compares spend and rise over: the window catches up with spend a few
/// minutes late, which over shorter intervals would look like spend that took nothing.
const FIT_INTERVAL: Duration = Duration::minutes(30);

/// The least time a fit's intervals cover.
const LEAST_FITTED: Duration = Duration::hours(4);

/// The least the account's sessions spent over a fit's intervals, in dollars.
const LEAST_FITTED_SPEND: f64 = 1.0;

/// How far the spend has to vary apart from the time it's spent over, for the fit to tell what each takes: 0 when
/// the sessions spent the same every interval, 1 when spend and time are unrelated.
const LEAST_VARIATION: f64 = 0.05;

/// The least utilization a dollar takes for a fit to count: less is spend that took nothing, but for rounding.
const LEAST_PER_DOLLAR: f64 = 1e-6;

/// How long a fit is used before it's fitted again.
pub(super) const FIT_KEPT: Duration = Duration::minutes(15);

/// How far back what the run's sessions spend is measured.
const SPENT_OVER: Duration = Duration::minutes(30);

/// How far back what the account's other sessions spend is measured, to project their use over what's left of the
/// window: they come in bursts, which over [`SPENT_OVER`] would read as their pace for hours.
const OTHERS_OVER: Duration = WINDOW;

/// The windows an account's run can end at, for the owner's end picker. `None` for an endpoint, which has none.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Windows {
    /// When each window from now resets, the first of them the one running now if there is one.
    pub boundaries: Vec<DateTime<Utc>>,
    /// When the account's weekly window resets, if it's known: the windows after it spend the next week's.
    pub weekly_reset: Option<DateTime<Utc>>,
    /// When the resets of its limits the account holds expire, as ends too: a reset that runs out unused is lost, as
    /// what's left of a window is at its boundary.
    pub reset_expiries: Vec<ResetExpiry>,
    /// Whether the deployment has a query API to pace by; a run can't start without one.
    pub metrics_query: bool,
    /// How much of the week a run ending at each boundary could use, as a suggested run's is estimated; `None` when
    /// the account's past week doesn't say, or without a query API.
    pub projection: Option<Projection>,
}

/// A held reset's expiry offered as an end ([`Windows::reset_expiries`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResetExpiry {
    pub at: DateTime<Utc>,
    /// How many of the account's resets expire then.
    pub count: u32,
    /// What a run ending then could use, as a boundary's [`Projection::caps`]; `None` without a projection or past
    /// the weekly reset.
    pub caps: Option<super::suggest::Caps>,
}

/// A reset of its limits an account holds that expires, as autopilot plans around it. Autopilot never uses one:
/// that stays the owner's to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Held {
    pub expires_at: DateTime<Utc>,
    pub count: u32,
    /// Whether it refills the five-hour window, which makes it room for pacing.
    pub clears_five_hour: bool,
}

/// The resets the account's quota lists as held that expire after `now`, the soonest first. Those it counts but
/// doesn't list, or that never expire, have no end to plan around.
pub fn held(quota: Option<&sloppod_protocol::api::Quota>, now: DateTime<Utc>) -> Vec<Held> {
    let mut held: Vec<Held> = quota
        .and_then(|q| q.banked_resets.as_ref())
        .map(|banked| {
            banked
                .resets
                .iter()
                .filter_map(|reset| {
                    let expires_at = DateTime::parse_from_rfc3339(reset.expires_at.as_deref()?)
                        .ok()?
                        .to_utc();
                    (expires_at > now && reset.count > 0).then(|| Held {
                        expires_at,
                        count: reset.count,
                        clears_five_hour: reset
                            .clears
                            .as_ref()
                            .is_some_and(|clears| clears.iter().any(|w| w == "five_hour")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    held.sort_by_key(|h| h.expires_at);
    held
}

/// The expiries of `held` offered as ends, each time once with how many expire then: those more than
/// [`super::SOONEST`] away and within a run's longest.
pub(super) fn expiries_offered(now: DateTime<Utc>, held: &[Held]) -> Vec<(DateTime<Utc>, u32)> {
    let mut offered: Vec<(DateTime<Utc>, u32)> = Vec::new();
    for h in held {
        if h.expires_at <= now + super::SOONEST || h.expires_at > now + super::LONGEST {
            continue;
        }
        match offered.last_mut() {
            Some((at, count)) if *at == h.expires_at => *count += h.count,
            _ => offered.push((h.expires_at, h.count)),
        }
    }
    offered
}

/// Windows' worth of room that held resets refilling the five-hour window give until `until`: those expiring from
/// `now` until then, which are lost unless used by then. Those expiring later are room in the window they expire in.
pub fn reset_room(held: &[Held], now: DateTime<Utc>, until: DateTime<Utc>) -> f64 {
    held.iter()
        .filter(|h| h.clears_five_hour && h.expires_at > now && h.expires_at <= until)
        .map(|h| f64::from(h.count))
        .sum()
}

/// A run's estimate at each of the [`Windows`]' boundaries, and what its caps go by, as a suggestion carries them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Projection {
    /// How much of the week is left, 0 to 1.
    pub left: f64,
    /// One a boundary: `None` past the weekly reset, which spends the next week's.
    pub caps: Vec<Option<super::suggest::Caps>>,
    pub slots: i32,
    pub ready: i64,
    pub rate_per_session: f64,
    pub other_use_per_hour: f64,
    pub need: Option<f64>,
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

/// Where a run picked to end at `ends_at` ends: at a held reset's expiry picked exactly; otherwise as [`snap`] has it,
/// or at a held reset's expiry after that and at or before `ends_at` (or within [`SNAP_SLACK`] after it), since the
/// room a reset gives lasts until then.
pub fn snap_held(
    now: DateTime<Utc>,
    resets_at: Option<DateTime<Utc>>,
    held: &[Held],
    ends_at: DateTime<Utc>,
) -> DateTime<Utc> {
    if held.iter().any(|h| h.expires_at == ends_at) {
        return ends_at;
    }
    let snapped = snap(now, resets_at, ends_at);
    let latest = ends_at.checked_add_signed(SNAP_SLACK).unwrap_or(ends_at);
    held.iter()
        .map(|h| h.expires_at)
        .filter(|at| *at > snapped && *at <= latest)
        .max()
        .unwrap_or(snapped)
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

/// The windows of the settings' account from now, for the end picker, with what a run on the settings' graph ending
/// at each could use; `None` for an endpoint, or an account that isn't the owner's.
pub async fn windows(
    state: &AppState,
    owner: &str,
    settings: &super::Settings,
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
    let (five_hour_used, resets_at) = window(quota.as_ref(), "five_hour");
    let (week_used, weekly_reset) = window(quota.as_ref(), "seven_day");
    let boundaries = offered(now, resets_at);
    let expiries = expiries_offered(now, &held(quota.as_ref(), now));
    let rates = match query_url(state) {
        Some(base) => {
            let query = Query { http: &HTTP, base };
            super::suggest::account_rates(&state.db, &query, owner, account, now).await?
        }
        None => None,
    };
    let left = (1.0 - week_used).clamp(0.0, 1.0);
    let ready = match rates {
        Some(_) => super::suggest::ready_items(&state.db, settings.graph_id).await?,
        None => 0,
    };
    let caps_at = |at: DateTime<Utc>| {
        let rates = rates.as_ref()?;
        weekly_reset.is_none_or(|reset| at <= reset).then(|| {
            super::suggest::project(
                now,
                (five_hour_used, resets_at),
                left,
                at,
                (i64::from(settings.slots), ready),
                rates,
            )
        })
    };
    let reset_expiries = expiries
        .into_iter()
        .map(|(at, count)| ResetExpiry {
            at,
            count,
            caps: caps_at(at),
        })
        .collect();
    let projection = match rates {
        Some(rates) => {
            let caps = boundaries.iter().map(|&at| caps_at(at)).collect();
            Some(Projection {
                left,
                caps,
                slots: settings.slots,
                ready,
                rate_per_session: rates.seven_day.per_slot,
                other_use_per_hour: rates.seven_day.others,
                need: rates.need,
            })
        }
        None => None,
    };
    Ok(Some(Windows {
        boundaries,
        weekly_reset,
        reset_expiries,
        metrics_query: query_url(state).is_some(),
        projection,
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

/// When an account's running five-hour window resets, which its windows' boundaries go by, and the resets it holds.
pub async fn five_hour_reset(
    db: &PgPool,
    account: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<(Option<DateTime<Utc>>, Vec<Held>)> {
    let quota = crate::quota::for_credential(db, account, now).await?;
    Ok((
        window(quota.as_ref(), "five_hour").1,
        held(quota.as_ref(), now),
    ))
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

/// How fast one session holding a slot of the run on the account spends the five-hour window, in utilization per
/// hour: the window's rise over the hours sessions held slots then (`slots_taken`, the gauge of them). Slots rather
/// than sessions in a turn, since most of a session's spend comes while it isn't in one (background commands that wake
/// it, sub-agents). The rise is every step up, so a window that resets in between doesn't count against it. `None`
/// without enough to measure it by: readings over less than [`LEAST_MEASURED`], slots held for less, or no rise.
pub fn rate(utilization: &[Reading], slots_taken: &[Reading]) -> Option<f64> {
    let (first, last) = (utilization.first()?, utilization.last()?);
    if last.0 - first.0 < LEAST_MEASURED.num_seconds() as f64 {
        return None;
    }
    let rise = rise(utilization);
    let held: Vec<Reading> = slots_taken
        .iter()
        .copied()
        .filter(|(at, _)| *at >= first.0 && *at <= last.0)
        .collect();
    let hours = slot_hours(&held);
    (rise > 0.0 && hours * 3600.0 >= LEAST_MEASURED.num_seconds() as f64).then(|| rise / hours)
}

/// What an account's five-hour window takes for its sloppod sessions' spend and for everything else.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    /// Utilization per dollar the sessions spend.
    pub per_dollar: f64,
    /// Utilization per hour the account's use outside sloppod takes.
    pub baseline: f64,
    /// What it was fitted over: how many intervals, the hours they cover and the dollars spent in them.
    pub intervals: u32,
    pub hours: f64,
    pub dollars: f64,
}

/// How the five-hour window's rise follows the dollars the account's sloppod sessions spent (`spent`: when, and how
/// much since the reading before), as rise ≈ per_dollar × dollars + baseline × hours, by least squares over intervals
/// of at least [`FIT_INTERVAL`]. An interval the window resets in is left out. A negative baseline fits as none.
/// `None` without enough to go by: under [`LEAST_FITTED`] of intervals or [`LEAST_FITTED_SPEND`] spent, spend that
/// hardly varies apart from time ([`LEAST_VARIATION`]), or no rise for it.
pub fn fit(utilization: &[Reading], spent: &[Reading]) -> Option<Fit> {
    let mut spent = spent.to_vec();
    spent.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut sums = Vec::with_capacity(spent.len());
    let mut sum = 0.0;
    for (_, dollars) in &spent {
        sum += dollars;
        sums.push(sum);
    }
    // What was spent up to and including `at`.
    let spent_by = |at: f64| match spent.partition_point(|(t, _)| *t <= at) {
        0 => 0.0,
        n => sums[n - 1],
    };
    let (mut xx, mut tt, mut xt, mut xy, mut ty) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut hours, mut dollars, mut intervals) = (0.0, 0.0, 0);
    let mut from = 0;
    for to in 1..utilization.len() {
        let (start, end) = (utilization[from], utilization[to]);
        if end.0 - start.0 < FIT_INTERVAL.num_seconds() as f64 {
            continue;
        }
        let interval = &utilization[from..=to];
        from = to;
        if interval.windows(2).any(|pair| pair[1].1 < pair[0].1) {
            continue;
        }
        let x = spent_by(end.0) - spent_by(start.0);
        let t = (end.0 - start.0) / 3600.0;
        let y = end.1 - start.1;
        (xx, tt, xt, xy, ty) = (xx + x * x, tt + t * t, xt + x * t, xy + x * y, ty + t * y);
        (hours, dollars, intervals) = (hours + t, dollars + x, intervals + 1);
    }
    if hours * 3600.0 < LEAST_FITTED.num_seconds() as f64 || dollars < LEAST_FITTED_SPEND {
        return None;
    }
    let det = xx * tt - xt * xt;
    if det <= LEAST_VARIATION * xx * tt {
        return None;
    }
    let baseline = (xx * ty - xt * xy) / det;
    let (per_dollar, baseline) = if baseline >= 0.0 {
        ((xy * tt - ty * xt) / det, baseline)
    } else {
        (xy / xx, 0.0)
    };
    let fit = Fit {
        per_dollar,
        baseline,
        intervals,
        hours,
        dollars,
    };
    (fit.per_dollar > LEAST_PER_DOLLAR).then_some(fit)
}

/// Dollars an hour a session holding one of a run's slots spends: what its sessions `spent` over the time its slots
/// were taken, from the gauge of them. Each reading holds until the next. `None` under [`LEAST_MEASURED`] of
/// session time, or with nothing spent.
pub fn per_slot(spent: f64, slots_taken: &[Reading]) -> Option<f64> {
    let hours = slot_hours(slots_taken);
    (hours * 3600.0 >= LEAST_MEASURED.num_seconds() as f64 && spent > 0.0).then(|| spent / hours)
}

/// A run's rate by spend, from `live`, what its sessions spent over the `slot_hours` they held its slots in the last
/// [`SPENT_OVER`], and `finished`, what its finished sessions took per hour of slot time on average, when that's known.
/// A session spends fastest while it reads itself in, so until the slot time covers the whole of [`SPENT_OVER`] the
/// live rate counts by the share of it measured and the finished sessions' for the rest: `blend`, or `spend` once
/// it's all live or there's nothing finished to lean on.
fn leaned(live: f64, slot_hours: f64, finished: Option<f64>) -> (f64, &'static str) {
    let share = slot_hours / (SPENT_OVER.num_seconds() as f64 / 3600.0);
    match finished {
        Some(finished) if share < 1.0 => (share * live + (1.0 - share) * finished, "blend"),
        _ => (live, "spend"),
    }
}

/// A fitted run's rate by spend: [`leaned`] from `live`, once its sessions have spent over enough slot time to measure
/// it ([`per_slot`]). Without, as when no slot was held of late, the finished sessions' rate (`finished`), or else the
/// run's `last` rate (`last`), so what's left of the window for it holds across the gap. `None` with none of them.
fn spend_rate(
    live: Option<f64>,
    slot_hours: f64,
    finished: Option<f64>,
    last: Option<f64>,
) -> Option<(f64, &'static str)> {
    match (live, finished) {
        (Some(live), _) => Some(leaned(live, slot_hours, finished)),
        (None, Some(finished)) => Some((finished, "finished")),
        (None, None) => last.map(|last| (last, "last")),
    }
}

/// The hours sessions held a run's slots over `slots_taken`, the gauge of them: each reading holds until the next.
pub(super) fn slot_hours(slots_taken: &[Reading]) -> f64 {
    slot_hours_within(slots_taken, f64::INFINITY)
}

/// [`slot_hours`], with each reading holding for `most` seconds at most: the gauge is only exported while a run goes,
/// so a gap in its readings is time with none going.
pub(super) fn slot_hours_within(slots_taken: &[Reading], most: f64) -> f64 {
    slots_taken
        .windows(2)
        .map(|pair| pair[0].1 * (pair[1].0 - pair[0].0).min(most) / 3600.0)
        .sum()
}

/// What a [`Measure`]'s rate, others and need were worked out from, for the record of the pass ([`record`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Basis {
    /// The account's fit, and when it was fitted.
    pub fit: Option<(DateTime<Utc>, Fit)>,
    /// What the run's own sessions spent over the last [`SPENT_OVER`], and the account's other sessions over the last
    /// [`OTHERS_OVER`], in dollars.
    pub spent: Option<f64>,
    pub others_spent: Option<f64>,
    /// The hours sessions held the run's slots over the last [`SPENT_OVER`].
    pub slot_hours: Option<f64>,
    /// Dollars an hour a session holding a slot spent then ([`per_slot`]).
    pub per_slot: Option<f64>,
    /// Dollars an hour of slot time the finished sessions spent, of those with both counted ([`paired_per_slot`]).
    pub finished_per_slot: Option<f64>,
    /// How long the sessions it goes by held a slot on average, in hours ([`slot_time`]).
    pub held_hours: Option<f64>,
    /// What the rate is by: `spend`; `blend`, the run's spend leaning on its finished sessions' while it has measured
    /// less than [`SPENT_OVER`] of slot time ([`leaned`]); `finished` or `last`, its finished sessions' rate or its own
    /// last one while it has too little slot time to measure ([`spend_rate`]); or `slots`, the account's whole rise
    /// over the time the run's slots were held.
    pub rate_by: Option<&'static str>,
    /// Where the need came from: what the run's finished sessions spent (`run_spend`), or the owner's earlier runs'
    /// (`earlier_spend`), or the rate times the slot time (`slot_time`).
    pub need_from: Option<&'static str>,
    /// Why the rate isn't by spend, when reading the spend failed.
    pub spend_error: Option<String>,
}

/// What the controller knows of a run's account at a pass, to pace it by.
#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    pub now: DateTime<Utc>,
    /// How much of the five-hour window is used, 0 to 1.
    pub used: f64,
    /// When the window running now resets; `None` when none is.
    pub resets_at: Option<DateTime<Utc>>,
    /// Whether the account's provider refuses the run's model now ([`crate::quota::limit_for`]).
    pub limited: bool,
    /// Utilization per hour per session holding a slot, once measured: by what the run's sessions spend,
    /// or by the account's whole rise until the account's spend is fitted.
    pub rate: Option<f64>,
    /// Utilization per hour the account's use other than the run's sessions takes, when the rate is by spend; `None`
    /// otherwise, as the account's whole rise counts it already.
    pub others: Option<f64>,
    /// How much of the window a session takes to see it through, from the run's finished sessions (earlier runs' when
    /// it has none yet).
    pub need: Option<f64>,
    /// The resets of its limits the account holds ([`held`]): those that refill the window and expire before it
    /// ends are room in it ([`reset_room`]).
    pub held: Vec<Held>,
    /// How many resets the account holds in all, listed or not and expiring or not, for the owner's reminder.
    pub resets_held: u32,
    pub basis: Basis,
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

    /// What's left of the window, with the held resets that are lost unless used in it.
    fn left(&self) -> f64 {
        let window = match self.resets_at {
            Some(at) if at > self.now => (1.0 - self.used).max(0.0),
            _ => 1.0,
        };
        window + self.reset_room()
    }

    /// Windows' worth of room the held resets expiring in the window running now give ([`reset_room`]).
    fn reset_room(&self) -> f64 {
        reset_room(&self.held, self.now, self.window_end())
    }
}

/// How the run is pacing, as last decided, for the owner to see on the run. Kept with the run as it's shown
/// (`autopilot_runs.pace`), so whichever replica answers or exports the gauges has it (ADR 38).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pace {
    pub at: DateTime<Utc>,
    /// Utilization per hour per session, once measured ([`Measure::rate`]).
    pub rate: Option<f64>,
    /// What the rate is by ([`Basis::rate_by`]), once there's one.
    pub rate_by: Option<&'static str>,
    /// Utilization per hour the account's other use takes, when the rate is by the run's sessions' spend.
    pub others: Option<f64>,
    /// How many sessions the window has room for, capped by the slots, once there's a rate.
    pub target: Option<i64>,
    /// How much of the window a session takes to see it through ([`Measure::need`]).
    pub need: Option<f64>,
    /// The account's fit the pass went by ([`Fit`]): five-hour utilization per dollar its sessions spend, and per hour
    /// its use outside sloppod takes, once fitted.
    pub per_dollar: Option<f64>,
    pub baseline: Option<f64>,
    /// Whether the window running now is the run's last.
    pub last_window: bool,
    /// Why it starts nothing now, when it doesn't.
    pub waiting: Option<String>,
    /// The same as a short code, for the record: `slots_full`, `limited`, `add_every`, `unmeasured_most`, `room`,
    /// `last_window`, `unmeasurable` or, with room to start one, `nothing_ready`.
    #[serde(skip)]
    pub waiting_for: Option<&'static str>,
    /// Whether the run is done: in its last window, with no session holding a slot and too little left of the window
    /// to see one through. Left going without a fit, it would start one anyway once its rate, with no slot held, goes
    /// unmeasured.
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
    let hours = (window_end - now).num_seconds().max(60) as f64 / 3600.0;
    // What's left of the window for the run, once the account's other use has had its share.
    let left = (measure.left() - measure.others.unwrap_or(0.0) * hours).max(0.0);
    let target = measure
        .rate
        .map(|rate| ((left / hours / rate).round() as i64).clamp(0, slots));
    let last_window = ends_at <= window_end;
    let short = last_window
        && measure
            .need
            .is_some_and(|need| left < (taken + 1) as f64 * need);
    let waiting = if taken >= slots {
        Some(("slots_full", "every slot is taken".to_owned()))
    } else if measure.limited {
        Some((
            "limited",
            match measure.resets_held {
                0 => "the account is at its usage limit".to_owned(),
                1 => "the account is at its usage limit; it holds a reset, which only you can use"
                    .to_owned(),
                n => format!(
                    "the account is at its usage limit; it holds {n} resets, which only you can use"
                ),
            },
        ))
    } else if taken > 0
        && let Some(at) = last_added
        && now < at + ADD_EVERY
    {
        Some((
            "add_every",
            format!(
                "it adds a session at most every {} minutes",
                ADD_EVERY.num_minutes()
            ),
        ))
    } else if measure.rate.is_none() && taken >= UNMEASURED_MOST {
        Some((
            "unmeasured_most",
            format!("without a measured rate it runs at most {UNMEASURED_MOST} sessions"),
        ))
    } else if let Some(target) = target
        && taken >= target
    {
        Some((
            "room",
            format!(
                "the window has room for {target} session{}",
                if target == 1 { "" } else { "s" }
            ),
        ))
    } else if short {
        Some((
            "last_window",
            "what's left of its last window wouldn't see another session through".to_owned(),
        ))
    } else {
        None
    };
    let (waiting_for, waiting) = waiting.unzip();
    Pace {
        at: now,
        rate: measure.rate,
        rate_by: measure.basis.rate_by,
        others: measure.others,
        target,
        need: measure.need,
        per_dollar: measure.basis.fit.map(|(_, fit)| fit.per_dollar),
        baseline: measure.basis.fit.map(|(_, fit)| fit.baseline),
        last_window,
        waiting,
        waiting_for,
        spent: short && taken == 0,
    }
}

/// A run's last pace, with the account it's on and its owner, for its gauges.
#[derive(Debug, Clone)]
pub struct Paced {
    pub account: Uuid,
    pub owner: String,
    pub pace: Pace,
}

/// The last pace of each run going, by run, as this replica last read or recorded them, for the gauges, which can't
/// wait on the database.
static PACES: LazyLock<Mutex<HashMap<Uuid, Paced>>> = LazyLock::new(Default::default);

/// The names a pace's rate may be by ([`Basis::rate_by`]).
const RATES_BY: [&str; 5] = ["spend", "blend", "finished", "last", "slots"];

/// A [`Pace`] as kept, read back: what it shows, without what's only for the record.
#[derive(Deserialize)]
struct Kept {
    at: DateTime<Utc>,
    rate: Option<f64>,
    rate_by: Option<String>,
    others: Option<f64>,
    target: Option<i64>,
    need: Option<f64>,
    per_dollar: Option<f64>,
    baseline: Option<f64>,
    last_window: bool,
    waiting: Option<String>,
}

impl From<Kept> for Pace {
    fn from(kept: Kept) -> Self {
        Pace {
            at: kept.at,
            rate: kept.rate,
            // One this build doesn't know reads as none.
            rate_by: kept
                .rate_by
                .and_then(|name| RATES_BY.into_iter().find(|by| *by == name)),
            others: kept.others,
            target: kept.target,
            need: kept.need,
            per_dollar: kept.per_dollar,
            baseline: kept.baseline,
            last_window: kept.last_window,
            waiting: kept.waiting,
            waiting_for: None,
            spent: false,
        }
    }
}

/// A run's last pace, if it's going and paced, whichever replica recorded it.
pub async fn last(db: &PgPool, run: Uuid) -> sqlx::Result<Option<Pace>> {
    let pace: Option<Option<sqlx::types::Json<Kept>>> =
        sqlx::query_scalar("select pace from autopilot_runs where id = $1 and stopped_at is null")
            .bind(run)
            .fetch_optional(db)
            .await?;
    Ok(pace.flatten().map(|pace| pace.0.into()))
}

/// Keeps `pace` as run `run`'s last, if it's going.
pub async fn keep(db: &PgPool, run: Uuid, pace: &Pace) -> sqlx::Result<()> {
    sqlx::query("update autopilot_runs set pace = $2 where id = $1 and stopped_at is null")
        .bind(run)
        .bind(sqlx::types::Json(pace))
        .execute(db)
        .await?;
    Ok(())
}

/// Reads every going run's last pace into this replica's, for the gauges: whichever replica recorded it, and none for
/// a run that isn't going any more.
pub async fn load(db: &PgPool) -> sqlx::Result<()> {
    let rows: Vec<(Uuid, Uuid, String, sqlx::types::Json<Kept>)> = sqlx::query_as(
        "select id, account, owner, pace from autopilot_runs where stopped_at is null and pace is not null",
    )
    .fetch_all(db)
    .await?;
    *PACES.lock().unwrap() = rows
        .into_iter()
        .map(|(run, account, owner, pace)| {
            let paced = Paced {
                account,
                owner,
                pace: pace.0.into(),
            };
            (run, paced)
        })
        .collect();
    Ok(())
}

/// A pace's rate, if it's by the run's sessions' spend, which is when it has `others`: one by the account's whole rise
/// counts the account's other use already, which a fitted pass's `others` would count again.
fn own_rate(pace: &Pace) -> Option<f64> {
    pace.others.and(pace.rate)
}

/// Every run's last pace, by run.
pub fn paces() -> Vec<(Uuid, Paced)> {
    PACES
        .lock()
        .unwrap()
        .iter()
        .map(|(run, paced)| (*run, paced.clone()))
        .collect()
}

pub fn forget(run: Uuid) {
    PACES.lock().unwrap().remove(&run);
}

/// Forgets the paces of runs that aren't going any more. A run stops on one replica, which forgets it there; every
/// other replica passed it too, and forgets it on its next pass, so whichever exports the gauges stops reporting it.
pub fn keep_going(going: &[Uuid]) {
    PACES.lock().unwrap().retain(|run, _| going.contains(run));
}

/// One [`decide`] in a pass, with what it was given.
#[derive(Debug, Clone)]
pub struct Decision {
    pub taken: i64,
    pub last_added: Option<DateTime<Utc>>,
    pub pace: Pace,
}

/// What one pass of the controller measured, decided and did for a run, which [`record`] keeps.
#[derive(Debug, Default)]
pub struct Pass {
    pub slots: i64,
    /// What it measured; `None` for a run on an endpoint, which isn't paced, or a pass that failed before.
    pub measure: Option<Measure>,
    /// Each decision, the first being what it acted on and the last how it stands now. It decides again after each
    /// session it starts or wakes.
    pub decisions: Vec<Decision>,
    /// The sessions it started, with their items, and those it woke.
    pub started: Vec<(Uuid, Uuid)>,
    pub woken: Vec<Uuid>,
    /// Whether it ended the run early: its last window had nothing to start, or an aimed run was stuck too long.
    pub ended: bool,
    /// With a slot free and room to start, nothing it may start was ready: what it waits on ([`super::waiting_on`]).
    pub nothing_ready: Option<Vec<super::Waiting>>,
    pub error: Option<String>,
}

impl Pass {
    /// A pass that couldn't measure the run's account, and starts nothing.
    pub fn unmeasurable(&mut self, taken: i64, why: String) {
        self.decisions.push(Decision {
            taken,
            last_added: None,
            pace: Pace {
                at: Utc::now(),
                rate: None,
                rate_by: None,
                others: None,
                target: None,
                need: None,
                per_dollar: None,
                baseline: None,
                last_window: false,
                waiting: Some(why),
                waiting_for: Some("unmeasurable"),
                spent: false,
            },
        });
    }

    /// Why it started nothing more: `failed` for a pass that failed, `nothing_ready` for one that found nothing it may
    /// start, else the code of the last decision's reason, or `unpaced` for a run on an endpoint and `draining` for one
    /// that has stopped starting sessions.
    fn waiting_for(&self) -> &'static str {
        if self.error.is_some() {
            return "failed";
        }
        if self.nothing_ready.is_some() {
            return "nothing_ready";
        }
        match self.decisions.last() {
            Some(decision) => decision.pace.waiting_for.unwrap_or("none"),
            None if self.measure.is_some() => "draining",
            None => "unpaced",
        }
    }
}

/// Keeps what a pass did for `run`: its last decision as the run's pace, which the run shows and the gauges export,
/// and the whole pass as an event, `sloppod.autopilot.paced`, to where the deployment collects logs.
pub async fn record(state: &AppState, run: &Run, pass: Pass) {
    // A run the pass ended was forgotten as it stopped.
    if !pass.ended
        && let Some(last) = pass.decisions.last()
    {
        if let Err(e) = keep(&state.db, run.id, &last.pace).await {
            tracing::warn!(run = %run.id, error = %e, "keeping an autopilot run's pace");
        }
        PACES.lock().unwrap().insert(
            run.id,
            Paced {
                account: run.account,
                owner: run.owner.clone(),
                pace: last.pace.clone(),
            },
        );
    }
    tracing::debug!(
        run = %run.id,
        waiting_for = pass.waiting_for(),
        started = pass.started.len(),
        woken = pass.woken.len(),
        "an autopilot pass"
    );
    state.events.emit_unattached(event(run, &pass));
}

/// The event recording a pass: what the run's account measured and what that was worked out from, the decision it
/// acted on, and what it did.
fn event(run: &Run, pass: &Pass) -> crate::events::Event {
    let rfc3339 = |at: DateTime<Utc>| at.to_rfc3339();
    let list = |ids: Vec<String>| ids.join("|");
    let basis = pass.measure.as_ref().map(|m| &m.basis);
    let fit = basis.and_then(|b| b.fit);
    let mut event = crate::events::Event::new("sloppod.autopilot.paced")
        .label("sloppod.credential.id", run.account.to_string())
        .label("sloppod.credential.owner", run.owner.clone())
        .label("sloppod.pace.waiting_for", pass.waiting_for())
        .label(
            "sloppod.pace.rate_by",
            basis.and_then(|b| b.rate_by).unwrap_or("none"),
        )
        .detail("sloppod.autopilot.run.id", run.id.to_string())
        .detail("sloppod.autopilot.graph.id", run.graph_id.to_string())
        .detail("sloppod.autopilot.ends_at", rfc3339(run.ends_at))
        .detail("sloppod.pace.slots", pass.slots)
        .detail("sloppod.pace.decisions", pass.decisions.len() as i64)
        .detail(
            "sloppod.pace.started",
            list(
                pass.started
                    .iter()
                    .map(|(session, item)| format!("{session}:{item}"))
                    .collect(),
            ),
        )
        .detail(
            "sloppod.pace.woken",
            list(pass.woken.iter().map(Uuid::to_string).collect()),
        )
        .detail("sloppod.pace.ended", pass.ended)
        .maybe("sloppod.pace.error", pass.error.clone())
        .maybe(
            "sloppod.pace.waiting_on",
            pass.nothing_ready.as_ref().map(|waiting| {
                list(
                    waiting
                        .iter()
                        .map(|w| format!("{}:{}", w.item_id, w.on))
                        .collect(),
                )
            }),
        );
    if let Some(m) = &pass.measure {
        event = event
            .detail("sloppod.pace.measured_at", rfc3339(m.now))
            .detail("sloppod.pace.used", m.used)
            .maybe("sloppod.pace.resets_at", m.resets_at.map(rfc3339))
            .detail("sloppod.pace.limited", m.limited)
            .detail("sloppod.pace.reset_room", m.reset_room())
            .maybe("sloppod.pace.need_from", m.basis.need_from)
            .maybe("sloppod.pace.held_hours", m.basis.held_hours)
            .maybe("sloppod.pace.spent", m.basis.spent)
            .maybe("sloppod.pace.others_spent", m.basis.others_spent)
            .maybe("sloppod.pace.slot_hours", m.basis.slot_hours)
            .maybe("sloppod.pace.per_slot", m.basis.per_slot)
            .maybe("sloppod.pace.finished_per_slot", m.basis.finished_per_slot)
            .maybe("sloppod.pace.spend_error", m.basis.spend_error.clone());
    }
    if let Some((at, fit)) = fit {
        event = event
            .detail("sloppod.pace.fit.at", rfc3339(at))
            .detail("sloppod.pace.fit.per_dollar", fit.per_dollar)
            .detail("sloppod.pace.fit.baseline", fit.baseline)
            .detail("sloppod.pace.fit.intervals", i64::from(fit.intervals))
            .detail("sloppod.pace.fit.hours", fit.hours)
            .detail("sloppod.pace.fit.dollars", fit.dollars);
    }
    if let Some(first) = pass.decisions.first() {
        let pace = &first.pace;
        event = event
            .detail("sloppod.pace.at", rfc3339(pace.at))
            .detail("sloppod.pace.taken", first.taken)
            .maybe("sloppod.pace.last_added", first.last_added.map(rfc3339))
            .maybe("sloppod.pace.rate", pace.rate)
            .maybe("sloppod.pace.others", pace.others)
            .maybe("sloppod.pace.need", pace.need)
            .maybe("sloppod.pace.target", pace.target)
            .detail("sloppod.pace.last_window", pace.last_window)
            .maybe("sloppod.pace.waiting", pace.waiting.clone());
    }
    if pass.decisions.len() > 1
        && let Some(last) = pass.decisions.last()
    {
        event = event
            .detail("sloppod.pace.then_taken", last.taken)
            .maybe("sloppod.pace.then_waiting", last.pace.waiting.clone());
    }
    event
}

/// The utilization gauge's name under either spelling.
pub(super) const UTILIZATION: &str = "sloppod[._]quota[._]utilization(_ratio)?";

/// The gauge of the slots taken of the run going on an account, under either spelling.
pub(super) const SLOTS_TAKEN: &str = "sloppod[._]autopilot[._]slots[._]taken";

/// Claude Code's counter of what a session spent, in dollars, under either spelling (as converted to Prometheus'
/// naming, with its unit and `_total`).
const COST: &str = "claude_code[._]cost[._]usage(_USD)?(_total)?";

/// Claude Code's counter of the tokens a session used, by `type` (`input`, `output`, `cacheRead`, `cacheCreation`), under
/// either spelling.
const TOKENS: &str = "claude_code[._]token[._]usage(_tokens)?(_total)?";

/// The most readings of a series a range query asks for.
const MOST_READINGS: i64 = 1000;

/// How far apart a range query from `start` to `end` asks for readings, in seconds: further apart over a long span, so
/// it stays within what a store answers for one series.
pub fn step(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    ((end - start).num_seconds() / MOST_READINGS).max(60)
}

/// A Prometheus-compatible query API (`/api/v1/query_range`).
pub struct Query<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
}

pub static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        // Under a store's own idle timeout (VictoriaMetrics' is a minute), so a pass doesn't reuse a connection the
        // store has just closed and fail with it.
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("building the metrics query client")
});

/// The label a series of a session's telemetry names the session by.
const SESSION: &str = "sloppod.session.id";

/// A label of a series under either spelling: as the runtime exports it (`sloppod.credential.id`), or as a store
/// that converts names to Prometheus' has it (`sloppod_credential_id`).
fn label<'a>(metric: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a str> {
    metric
        .get(name)
        .or_else(|| metric.get(&name.replace('.', "_")))
        .and_then(Value::as_str)
}

/// What one series of Claude Code's cost counter says was spent: the session it's stamped with, the account it spent
/// on, and how much it rose between readings: a reading below the one before is a process that started over, so all of
/// it was spent since.
#[derive(Debug, Clone, PartialEq)]
pub struct Spent {
    pub session: Option<Uuid>,
    pub account: Option<Uuid>,
    /// Where the endpoint is, for a series stamped with an endpoint model (`sloppod.model` =
    /// `endpoint:<location>:<model>`), which Claude Code prices at Anthropic's rates all the same, so its dollars aren't what was spent.
    pub endpoint: Option<String>,
    /// When, and how many dollars since the reading before.
    pub steps: Vec<Reading>,
}

/// What one series of Claude Code's token counter on an endpoint model says was used: the model's id
/// (`endpoint:<location>:<model>`), the tokens' type, and how many since the reading before.
#[derive(Debug, Clone, PartialEq)]
pub struct Tokens {
    pub model: String,
    pub kind: String,
    pub steps: Vec<Reading>,
}

impl Tokens {
    pub fn total(&self) -> f64 {
        self.steps.iter().map(|(_, tokens)| tokens).sum()
    }
}

impl Spent {
    pub fn total(&self) -> f64 {
        self.steps.iter().map(|(_, dollars)| dollars).sum()
    }
}

/// A series' labels and readings.
type Series = (serde_json::Map<String, Value>, Vec<Reading>);

impl Query<'_> {
    /// Every series of a metric from `start` to `end`, a minute apart or more, or only a session's if `session` says
    /// which. `name` is a regex of its name under either spelling. With `summed`, each reading is the sum of the points
    /// since the one before (`sum_over_time`), which is how a delta counter's are read.
    async fn series(
        &self,
        name: &str,
        summed: bool,
        session: Option<Uuid>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Series>> {
        let step = step(start, end);
        let selectors = match session {
            None => vec![format!("{{__name__=~\"{name}\"}}")],
            // The session's label under either spelling, as `label` reads it: a store has only one of them. Quoted, as
            // Prometheus before 3.0 parses a name with dots only so.
            Some(session) => [SESSION.to_string(), SESSION.replace('.', "_")]
                .into_iter()
                .map(|label| format!("{{__name__=~\"{name}\", \"{label}\"=\"{session}\"}}"))
                .collect(),
        };
        let query = selectors
            .into_iter()
            .map(|selector| {
                if summed {
                    format!("sum_over_time({selector}[{step}s])")
                } else {
                    selector
                }
            })
            .collect::<Vec<_>>()
            .join(" or ");
        let url = reqwest::Url::parse_with_params(
            &format!("{}/api/v1/query_range", self.base.trim_end_matches('/')),
            &[
                ("query", query),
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
        let mut found = Vec::new();
        for series in body["data"]["result"].as_array().into_iter().flatten() {
            let Some(metric) = series["metric"].as_object() else {
                continue;
            };
            let readings = series["values"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|point| {
                    let at = point[0].as_f64()?;
                    let value = point[1].as_str()?.parse::<f64>().ok()?;
                    Some((at, value))
                })
                .collect();
            found.push((metric.clone(), readings));
        }
        Ok(found)
    }

    /// A gauge's readings for an account from `start` to `end`, a minute apart or more, for one window of it if `window`
    /// says which. `name` is a regex of the gauge's name under either spelling. Series that differ in other labels
    /// are merged, keeping the highest reading at each time.
    pub(super) async fn readings(
        &self,
        name: &str,
        account: Uuid,
        window: Option<&str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Reading>> {
        let account = account.to_string();
        let mut merged: BTreeMap<i64, f64> = BTreeMap::new();
        for (metric, readings) in self.series(name, false, None, start, end).await? {
            if label(&metric, "sloppod.credential.id") != Some(account.as_str())
                || window.is_some_and(|w| label(&metric, "sloppod.quota.window") != Some(w))
            {
                continue;
            }
            for (at, value) in readings {
                let kept = merged.entry(at as i64).or_insert(value);
                *kept = kept.max(value);
            }
        }
        Ok(merged
            .into_iter()
            .map(|(at, value)| (at as f64, value))
            .collect())
    }

    /// What every session spent from `start` to `end`, or only `session` if it says which, by Claude Code's cost
    /// counter, a series at a time.
    pub async fn spent(
        &self,
        session: Option<Uuid>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Spent>> {
        let uuid = |metric: &serde_json::Map<String, Value>, name| {
            label(metric, name).and_then(|id| Uuid::parse_str(id).ok())
        };
        let endpoint = |metric: &serde_json::Map<String, Value>| {
            label(metric, "sloppod.model")
                .and_then(|model| model.strip_prefix("endpoint:"))
                .map(|rest| rest.split_once(':').map_or(rest, |(at, _)| at).to_owned())
        };
        Ok(self
            .counter(COST, session, start, end)
            .await?
            .into_iter()
            .map(|(metric, steps)| Spent {
                session: uuid(&metric, SESSION),
                account: uuid(&metric, "sloppod.credential.id"),
                endpoint: endpoint(&metric),
                steps,
            })
            .collect())
    }

    /// The tokens `session` used on endpoint models from `start` to `end`, by Claude Code's token counter, a series at
    /// a time: the series stamped with an endpoint model (`sloppod.model` = `endpoint:<location>:<model>`).
    pub async fn endpoint_tokens(
        &self,
        session: Uuid,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Tokens>> {
        Ok(self
            .counter(TOKENS, Some(session), start, end)
            .await?
            .into_iter()
            .filter_map(|(metric, steps)| {
                let model =
                    label(&metric, "sloppod.model").filter(|m| m.starts_with("endpoint:"))?;
                Some(Tokens {
                    model: model.to_owned(),
                    kind: label(&metric, "type").unwrap_or_default().to_owned(),
                    steps,
                })
            })
            .collect())
    }

    /// How much each series of a counter rose from `start` to `end`, or only `session`'s if it says which, between
    /// readings. Sessions export counters as deltas, stamped so ([`TEMPORALITY`]); what's left from before was
    /// cumulative, and is read as such: a reading below the one before is a process that started over, so all of it
    /// was spent since.
    async fn counter(
        &self,
        name: &str,
        session: Option<Uuid>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Series>> {
        let delta =
            |metric: &serde_json::Map<String, Value>| label(metric, TEMPORALITY) == Some("delta");
        let deltas = self
            .series(name, true, session, start, end)
            .await?
            .into_iter()
            .filter(|(metric, _)| delta(metric))
            .map(|(metric, readings)| {
                // The first reading sums what came before `start`.
                let steps = readings
                    .into_iter()
                    .filter(|(at, _)| {
                        *at > start.timestamp() as f64 && *at <= end.timestamp() as f64
                    })
                    .collect();
                (metric, steps)
            });
        let cumulative = self
            .series(name, false, session, start, end)
            .await?
            .into_iter()
            .filter(|(metric, _)| !delta(metric))
            .map(|(metric, readings)| {
                // A series whose first reading comes after `start` began within the span: its process started there,
                // from nothing, so all of that first reading was spent in it.
                let steps = readings
                    .first()
                    .filter(|(at, _)| *at > start.timestamp() as f64)
                    .copied()
                    .into_iter()
                    .chain(readings.windows(2).map(|pair| {
                        let (before, now) = (pair[0].1, pair[1].1);
                        (pair[1].0, if now < before { now } else { now - before })
                    }))
                    .collect();
                (metric, steps)
            });
        Ok(deltas.chain(cumulative).collect())
    }

    /// An account's [`rate`] per session holding a slot over the last [`MEASURED_OVER`] before `now`.
    pub async fn rate(&self, account: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<f64>> {
        let start = now - MEASURED_OVER;
        let utilization = self
            .readings(UTILIZATION, account, Some("five_hour"), start, now)
            .await?;
        let slots_taken = self
            .readings(SLOTS_TAKEN, account, None, start, now)
            .await?;
        Ok(rate(&utilization, &slots_taken))
    }
}

/// How long sessions autopilot started held one of a run's slots on average, among those that finished, their work
/// landed: the run's own, or the owner's earlier runs' when it has none yet. One with none counted, from before
/// slot time was, isn't averaged.
pub(super) async fn slot_time(db: &PgPool, run: &Run) -> sqlx::Result<Option<Duration>> {
    let average = async |only_this_run: bool| -> sqlx::Result<Option<f64>> {
        sqlx::query_scalar(
            "select avg(t)::float8 from ( \
               select sum(r.slot_seconds) as t from autopilot_run_sessions r \
               join sessions s on s.id = r.session_id join autopilot_runs a on a.id = r.run_id \
               where s.settled_at is not null and a.owner = $1 \
                 and (not $3 or r.session_id in (select session_id from autopilot_run_sessions where run_id = $2)) \
               group by r.session_id having sum(r.slot_seconds) > 0) finished",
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
    let model: Option<String> =
        sqlx::query_scalar("select model from autopilot_settings where graph_id = $1")
            .bind(run.graph_id)
            .fetch_optional(&state.db)
            .await?
            .flatten();
    let (used, resets_at) = window(quota.as_ref(), "five_hour");
    let held = held(quota.as_ref(), now);
    let resets_held = quota
        .as_ref()
        .and_then(|q| q.banked_resets.as_ref())
        .map_or(0, |banked| banked.count);
    let query = Query { http: &HTTP, base };
    let mut basis = Basis::default();
    let by_spend = match by_spend(&state.db, &query, run, now, &mut basis).await {
        Ok(by_spend) => by_spend,
        Err(e) => {
            let error = format!("{e:#}");
            tracing::warn!(run = %run.id, error, "reading what an autopilot run's sessions spend");
            basis.spend_error = Some(error);
            None
        }
    };
    let held_hours = slot_time(&state.db, run)
        .await?
        .map(|turn| turn.num_seconds() as f64 / 3600.0);
    basis.held_hours = held_hours;
    let last_rate = last(&state.db, run.id).await?.as_ref().and_then(own_rate);
    let by_spend = by_spend.and_then(|by_spend| {
        let (rate, by) = spend_rate(
            by_spend.rate,
            basis.slot_hours.unwrap_or(0.0),
            by_spend.finished,
            last_rate,
        )?;
        Some((by_spend, rate, by))
    });
    let (rate, others, need) = match by_spend {
        Some((by_spend, rate, by)) => {
            basis.rate_by = Some(by);
            (
                Some(rate),
                Some(by_spend.others),
                by_spend
                    .need
                    .or_else(|| held_hours.map(|hours| rate * hours)),
            )
        }
        // Unfitted, or with nothing yet to go by: the account's whole rise, which counts its other use already.
        None => {
            let rate = match query.rate(run.account, now).await {
                Ok(rate) => rate,
                Err(e) => return Ok(Err(format!("reading the metrics: {e:#}"))),
            };
            (
                rate,
                None,
                rate.zip(held_hours).map(|(rate, hours)| rate * hours),
            )
        }
    };
    if basis.rate_by.is_none() && rate.is_some() {
        basis.rate_by = Some("slots");
    }
    if need.is_some() && basis.need_from.is_none() {
        basis.need_from = Some("slot_time");
    }
    Ok(Ok(Some(Measure {
        now,
        used,
        resets_at,
        limited: quota.is_some_and(|q| crate::quota::limit_for(&q, model.as_deref()).is_some()),
        rate,
        others,
        need,
        held,
        resets_held,
        basis,
    })))
}

/// An account's [`fit`] over the [`FITTED_OVER`] before a time, and what each session spent over it in all.
#[derive(Debug, Clone, Default)]
pub struct Fitted {
    pub fit: Option<Fit>,
    pub totals: HashMap<Uuid, f64>,
}

impl Query<'_> {
    /// An account's [`Fitted`] at `now`.
    pub async fn fitted(&self, account: Uuid, now: DateTime<Utc>) -> anyhow::Result<Fitted> {
        let start = now - FITTED_OVER;
        let utilization = self
            .readings(UTILIZATION, account, Some("five_hour"), start, now)
            .await?;
        let spent = self.spent(None, start, now).await?;
        let mut totals: HashMap<Uuid, f64> = HashMap::new();
        for series in &spent {
            if let Some(session) = series.session {
                *totals.entry(session).or_default() += series.total();
            }
        }
        Ok(Fitted {
            fit: fit_spent(&utilization, &spent, account),
            totals,
        })
    }
}

/// An account's [`fit`] of one window's `utilization` to what its sessions `spent`, over the readings [`stamped`].
pub(super) fn fit_spent(utilization: &[Reading], spent: &[Spent], account: Uuid) -> Option<Fit> {
    let steps: Vec<Reading> = spent
        .iter()
        .filter(|series| series.account == Some(account))
        .flat_map(|series| series.steps.iter().copied())
        .collect();
    fit(&stamped(utilization, spent), &steps)
}

/// The `utilization` readings from the first spend stamped with an account on: before the runtime stamped it, the
/// window rose with none of it counted, which would read as use outside sloppod.
pub(super) fn stamped(utilization: &[Reading], spent: &[Spent]) -> Vec<Reading> {
    let since = labelled_since(spent).unwrap_or(f64::MIN);
    utilization
        .iter()
        .copied()
        .filter(|(at, _)| *at >= since)
        .collect()
}

/// When the earliest spend stamped with an account was: whatever account, as the runtime stamps every session's.
fn labelled_since(spent: &[Spent]) -> Option<f64> {
    spent
        .iter()
        .filter(|series| series.account.is_some())
        .filter_map(|series| series.steps.first().map(|(at, _)| *at))
        .min_by(f64::total_cmp)
}

type FittedAt = (DateTime<Utc>, Fitted);

/// Each account's last [`Fitted`], and when it was read: fitting reads days of every session's spend, so it's done
/// every [`FIT_KEPT`] rather than every pass.
static FITTED: LazyLock<Mutex<HashMap<Uuid, FittedAt>>> = LazyLock::new(Default::default);

/// An account's [`Fit`] as last read, if it was read since `since`, with no query.
pub fn fit_read_since(account: Uuid, since: DateTime<Utc>) -> Option<Fit> {
    FITTED
        .lock()
        .unwrap()
        .get(&account)
        .filter(|(at, _)| *at >= since)
        .and_then(|(_, fitted)| fitted.fit)
}

pub async fn fitted(
    query: &Query<'_>,
    account: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<FittedAt> {
    if let Some((at, fitted)) = FITTED.lock().unwrap().get(&account)
        && now < *at + FIT_KEPT
    {
        return Ok((*at, fitted.clone()));
    }
    let fitted = query.fitted(account, now).await?;
    FITTED
        .lock()
        .unwrap()
        .insert(account, (now, fitted.clone()));
    Ok((now, fitted))
}

/// A run's pace by what its sessions spend.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BySpend {
    /// Utilization per hour per session holding a slot, by what they spent ([`per_slot`]); `None` with too little
    /// slot time to measure.
    rate: Option<f64>,
    others: f64,
    need: Option<f64>,
    /// Utilization per hour of slot time its finished sessions took ([`paired_per_slot`]).
    finished: Option<f64>,
}

/// A run's [`BySpend`] at `now`: its sessions' spend over the last [`SPENT_OVER`] per hour a session held a slot, and
/// the account's other sessions' per hour over the last [`OTHERS_OVER`], in utilization by the account's [`fit`], with
/// its baseline added to the others ([`others`]); and what its finished sessions (the owner's earlier runs' when it has none yet) spent each on
/// average, in all. `None` until the account's spend is fitted. What it goes by goes
/// in `basis` as it's read, so the record has it even when it comes to `None`.
async fn by_spend(
    db: &PgPool,
    query: &Query<'_>,
    run: &Run,
    now: DateTime<Utc>,
    basis: &mut Basis,
) -> anyhow::Result<Option<BySpend>> {
    let (fitted_at, fitted) = fitted(query, run.account, now).await?;
    let Some(fit) = fitted.fit else {
        return Ok(None);
    };
    basis.fit = Some((fitted_at, fit));
    let own: HashSet<Uuid> =
        sqlx::query_scalar("select session_id from autopilot_run_sessions where run_id = $1")
            .bind(run.id)
            .fetch_all(db)
            .await?
            .into_iter()
            .collect();
    let (spent, others_spent) = split_spent(
        &query.spent(None, now - OTHERS_OVER, now).await?,
        &own,
        run.account,
        now,
    );
    let slots_taken = query
        .readings(SLOTS_TAKEN, run.account, None, now - SPENT_OVER, now)
        .await?;
    basis.spent = Some(spent);
    basis.others_spent = Some(others_spent);
    basis.slot_hours = Some(slot_hours(&slots_taken));
    let per_slot = per_slot(spent, &slots_taken);
    basis.per_slot = per_slot;
    let (mut need, mut finished_per_slot) = (None, None);
    for only_this_run in [true, false] {
        let finished = finished(db, run, only_this_run, now - FITTED_OVER).await?;
        let totals: Vec<f64> = finished
            .iter()
            .filter_map(|(id, _)| fitted.totals.get(id).copied())
            .filter(|total| *total > 0.0)
            .collect();
        if need.is_none() && !totals.is_empty() {
            need = Some(fit.per_dollar * totals.iter().sum::<f64>() / totals.len() as f64);
            basis.need_from = Some(if only_this_run {
                "run_spend"
            } else {
                "earlier_spend"
            });
        }
        if finished_per_slot.is_none() {
            finished_per_slot = paired_per_slot(&finished, &fitted.totals);
        }
        if need.is_some() && finished_per_slot.is_some() {
            break;
        }
    }
    basis.finished_per_slot = finished_per_slot;
    Ok(Some(BySpend {
        rate: per_slot.map(|dollars| fit.per_dollar * dollars),
        others: others(&fit, others_spent),
        need,
        finished: finished_per_slot.map(|dollars| fit.per_dollar * dollars),
    }))
}

/// Dollars an hour of slot time the `finished` sessions spent in all, of those with both their spend in `totals` and
/// slot time counted, so both come from the same sessions. `None` without any such session.
fn paired_per_slot(finished: &[(Uuid, f64)], totals: &HashMap<Uuid, f64>) -> Option<f64> {
    let (dollars, seconds) = finished
        .iter()
        .filter_map(|(id, seconds)| Some((*totals.get(id)?, *seconds)))
        .filter(|(dollars, seconds)| *dollars > 0.0 && *seconds > 0.0)
        .fold((0.0, 0.0), |(d, s), (dollars, seconds)| {
            (d + dollars, s + seconds)
        });
    (seconds > 0.0).then(|| dollars / (seconds / 3600.0))
}

/// What the run's own sessions (`own`) spent over the last [`SPENT_OVER`] before `now`, and the account's other
/// sessions over all of `spent`, in dollars.
fn split_spent(
    spent: &[Spent],
    own: &HashSet<Uuid>,
    account: Uuid,
    now: DateTime<Utc>,
) -> (f64, f64) {
    let since = (now - SPENT_OVER).timestamp() as f64;
    let (mut run, mut others) = (0.0, 0.0);
    for series in spent {
        if series.session.is_some_and(|id| own.contains(&id)) {
            run += series
                .steps
                .iter()
                .filter(|(at, _)| *at > since)
                .map(|(_, dollars)| dollars)
                .sum::<f64>();
        } else if series.account == Some(account) {
            others += series.total();
        }
    }
    (run, others)
}

/// Utilization per hour the account's use other than the run's sessions takes, by `fit`, its other sessions having
/// spent `dollars` over the last [`OTHERS_OVER`]: what they spent per hour, plus its use outside sloppod.
fn others(fit: &Fit, dollars: f64) -> f64 {
    fit.baseline + fit.per_dollar * dollars / (OTHERS_OVER.num_seconds() as f64 / 3600.0)
}

/// The sessions autopilot started or woke since `since` that have finished, their work landed: the run's own, or the
/// owner's runs' with `only_this_run` false, each with the seconds it held a slot in all, over every run it was in.
async fn finished(
    db: &PgPool,
    run: &Run,
    only_this_run: bool,
    since: DateTime<Utc>,
) -> sqlx::Result<Vec<(Uuid, f64)>> {
    sqlx::query_as(
        "select distinct r.session_id, \
           (select sum(t.slot_seconds) from autopilot_run_sessions t where t.session_id = r.session_id)::float8 \
         from autopilot_run_sessions r \
         join sessions s on s.id = r.session_id join autopilot_runs a on a.id = r.run_id \
         where s.settled_at is not null and a.owner = $1 and r.added_at > $4 \
           and (not $3 or r.run_id = $2)",
    )
    .bind(&run.owner)
    .bind(run.id)
    .bind(only_this_run)
    .bind(since)
    .fetch_all(db)
    .await
}

/// When a run last added a session, started or woken.
pub async fn last_added(db: &PgPool, run: Uuid) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar("select max(added_at) from autopilot_run_sessions where run_id = $1")
        .bind(run)
        .fetch_one(db)
        .await
}

/// Counts a controller's tick, `every`, towards the slot time of each session holding a slot of `run`, if it's going:
/// sampled as the slots taken gauge is, a minute at a time. Passes on several replicas count each minute once (ADR 38):
/// a run counted in this minute of the clock isn't counted again in it. Says whether it counted.
pub async fn count_slots(db: &PgPool, run: Uuid, every: std::time::Duration) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    let due = sqlx::query(
        "update autopilot_runs set slots_counted_at = date_trunc('minute', now()) where id = $1 and stopped_at is null \
           and (slots_counted_at is null or slots_counted_at < date_trunc('minute', now()))",
    )
    .bind(run)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if due {
        sqlx::query(
            "update autopilot_run_sessions r set slot_seconds = r.slot_seconds + $2 from sessions s \
             where r.run_id = $1 and s.id = r.session_id and s.autopilot_run = r.run_id \
               and s.phase not in ('parked', 'stopped') and s.deleted_at is null",
        )
        .bind(run)
        .bind(every.as_secs() as i32)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(due)
}

/// What the tests here and the runtime's tests share.
#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use std::collections::HashMap;

    use axum::extract::Query as Params;
    use axum::routing::get;
    use serde_json::{Value, json};

    use super::*;

    pub fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
    }

    pub fn a_run() -> Run {
        Run {
            id: Uuid::now_v7(),
            graph_id: Uuid::now_v7(),
            owner: "dev".into(),
            account: Uuid::now_v7(),
            started_at: at(-60),
            ends_at: at(LATER),
            stopped_at: None,
            stop_reason: None,
            released: false,
            stop_requested_at: None,
            target: None,
            groomer: None,
            waiting_on: None,
            stuck_since: None,
            quota_at_start: None,
            quota_at_stop: None,
            digest_session: None,
            digest: None,
            digest_at: None,
            digest_error: None,
            auto_approve: true,
        }
    }

    /// A pass that measured by spend, started a session, and then waited.
    pub fn a_full_pass() -> (Pass, Uuid, Uuid) {
        let fit = Fit {
            per_dollar: 0.01,
            baseline: 0.02,
            intervals: 10,
            hours: 5.0,
            dollars: 23.0,
        };
        let measure = Measure {
            others: Some(0.03),
            basis: Basis {
                fit: Some((at(-5), fit)),
                spent: Some(2.0),
                others_spent: Some(0.5),
                slot_hours: Some(1.0),
                per_slot: Some(2.0),
                finished_per_slot: Some(1.5),
                held_hours: Some(0.5),
                rate_by: Some("spend"),
                need_from: Some("run_spend"),
                spend_error: None,
            },
            ..measure(Some(0.1))
        };
        let first = decide(&measure, 8, 1, Some(at(-30)), at(LATER));
        let then = decide(&measure, 8, 2, Some(at(0)), at(LATER));
        let (session, item) = (Uuid::now_v7(), Uuid::now_v7());
        let pass = Pass {
            slots: 8,
            measure: Some(measure),
            decisions: vec![
                Decision {
                    taken: 1,
                    last_added: Some(at(-30)),
                    pace: first,
                },
                Decision {
                    taken: 2,
                    last_added: Some(at(0)),
                    pace: then,
                },
            ],
            started: vec![(session, item)],
            ..Default::default()
        };
        (pass, session, item)
    }

    pub fn a_pass_event() -> crate::events::Event {
        event(&a_run(), &a_full_pass().0)
    }

    /// A run going with a pace, for the gauges: its id.
    pub fn a_pace_going() -> Uuid {
        let run = a_run();
        let (pass, _, _) = a_full_pass();
        PACES.lock().unwrap().insert(
            run.id,
            Paced {
                account: run.account,
                owner: run.owner,
                pace: pass.decisions.last().unwrap().pace.clone(),
            },
        );
        run.id
    }

    /// A query API answering a range query for the utilization, the sessions in a turn, the slots taken or the cost
    /// with those of `series`.
    pub async fn query_api(series: Vec<Value>) -> String {
        recording_query_api(series).await.0
    }

    /// A [`query_api`] that also keeps the queries it was asked.
    pub async fn recording_query_api(
        series: Vec<Value>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let asked_queries = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = asked_queries.clone();
        let app = axum::Router::new().route(
            "/api/v1/query_range",
            get(move |Params(params): Params<HashMap<String, String>>| {
                let series = series.clone();
                kept.lock().unwrap().push(params["query"].clone());
                async move {
                    let kind = |name: &str| {
                        ["utilization", "turn", "slots", "cost", "token"]
                            .into_iter()
                            .find(|kind| name.contains(kind))
                    };
                    let asked = kind(&params["query"]);
                    // A delta series' readings are sums over each step; read as it is, it says nothing useful.
                    let summed = params["query"].starts_with("sum_over_time(")
                        && params["query"].ends_with(&format!("[{}s])", params["step"]));
                    let result: Vec<Value> = series
                        .into_iter()
                        .filter(|s| kind(s["metric"]["__name__"].as_str().unwrap()) == asked)
                        .filter(|s| summed || s["metric"]["sloppod.temporality"] != "delta")
                        .filter(|s| selects(&params["query"], &s["metric"]))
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
        (base, asked_queries)
    }

    /// Whether a series' labels match a session's in `query`, as a store matches them: under the spelling the query
    /// names, exactly. A query that names no session matches every series.
    pub fn selects(query: &str, metric: &Value) -> bool {
        let wanted: Vec<(String, &str)> = [SESSION.to_string(), SESSION.replace('.', "_")]
            .into_iter()
            .flat_map(|label| {
                let prefix = format!("\"{label}\"=\"");
                query
                    .match_indices(&prefix)
                    .filter_map(|(i, _)| query[i + prefix.len()..].split('"').next())
                    .map(|id| (label.clone(), id))
                    .collect::<Vec<_>>()
            })
            .collect();
        wanted.is_empty()
            || wanted
                .iter()
                .any(|(label, id)| metric[label.as_str()].as_str() == Some(*id))
    }

    pub fn series(metric: Value, values: &[(i64, f64)]) -> Value {
        json!({
            "metric": metric,
            "values": values
                .iter()
                .map(|(m, v)| json!([at(*m).timestamp(), v.to_string()]))
                .collect::<Vec<_>>(),
        })
    }

    pub fn measure(rate: Option<f64>) -> Measure {
        Measure {
            now: at(0),
            used: 0.4,
            resets_at: Some(at(120)),
            limited: false,
            rate,
            others: None,
            // Half an hour at the rate.
            need: rate.map(|rate| rate / 2.0),
            held: Vec::new(),
            resets_held: 0,
            basis: Basis::default(),
        }
    }

    pub const LATER: i64 = 24 * 60;
}

#[cfg(test)]
mod tests {
    use axum::routing::get;
    use serde_json::json;

    use super::test_util::measure;
    use super::test_util::*;
    use super::*;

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

    fn held_reset(expires_at: i64, count: u32, clears_five_hour: bool) -> Held {
        Held {
            expires_at: at(expires_at),
            count,
            clears_five_hour,
        }
    }

    #[test]
    fn a_held_reset_expiring_in_the_window_is_room_in_it() {
        let m = measure(Some(0.1));
        // 60% left over two hours at 10% an hour a session.
        assert_eq!(decide(&m, 20, 0, None, at(LATER)).target, Some(3));
        // A reset refilling the window that expires in it is a window more, lost unless it's used by then.
        let with = |held| Measure { held, ..m.clone() };
        assert_eq!(
            decide(&with(vec![held_reset(60, 1, true)]), 20, 0, None, at(LATER)).target,
            Some(8)
        );
        // One expiring after the window is room in the window it expires in, not this one; one that doesn't refill
        // the window isn't room in it.
        for held in [held_reset(300, 1, true), held_reset(60, 1, false)] {
            assert_eq!(
                decide(&with(vec![held]), 20, 0, None, at(LATER)).target,
                Some(3)
            );
        }
        // In the last window, a run whose window is all but used isn't spent while a reset expiring in it is held.
        let nearly_used = Measure {
            used: 0.97,
            ..m.clone()
        };
        assert!(decide(&nearly_used, 20, 0, None, at(120)).spent);
        let with_reset = Measure {
            held: vec![held_reset(60, 1, true)],
            ..nearly_used
        };
        assert!(!decide(&with_reset, 20, 0, None, at(120)).spent);
    }

    #[test]
    fn a_limited_run_says_it_holds_resets_only_the_owner_uses() {
        let limited = Measure {
            limited: true,
            held: vec![held_reset(60, 1, true), held_reset(900, 2, false)],
            resets_held: 3,
            ..measure(Some(0.01))
        };
        assert_eq!(
            decide(&limited, 8, 0, None, at(LATER)).waiting.as_deref(),
            Some("the account is at its usage limit; it holds 3 resets, which only you can use")
        );
    }

    #[test]
    fn a_held_resets_expiry_is_an_end() {
        let held = [
            held_reset(400, 1, true),
            held_reset(400, 1, true),
            held_reset(10, 1, true),
            held_reset(8 * 24 * 60, 1, true),
        ];
        let mut sorted = held.to_vec();
        sorted.sort_by_key(|h| h.expires_at);
        // Each time once with how many expire then, leaving out one too soon to wrap up by and one past a week.
        assert_eq!(expiries_offered(at(0), &sorted), vec![(at(400), 2)]);
        // An end picked at an expiry keeps it, rather than stopping at the boundary before it; within the slack too.
        let snap = |ends_at| snap_held(at(0), Some(at(40)), &held, ends_at);
        assert_eq!(snap(at(400)), at(400));
        assert_eq!(snap(at(397)), at(400));
        // Past it, the boundary before is still the end, or the expiry where that comes later.
        assert_eq!(snap(at(500)), at(400));
        assert_eq!(snap(at(700)), at(640));
        assert_eq!(snap(at(330)), at(40));
        // One picked exactly is kept: just before a boundary, or with another a moment after it.
        let held = [
            held_reset(338, 1, true),
            held_reset(400, 1, true),
            held_reset(403, 1, true),
        ];
        let snap = |ends_at| snap_held(at(0), Some(at(40)), &held, ends_at);
        assert_eq!(snap(at(338)), at(338));
        assert_eq!(snap(at(400)), at(400));
        assert_eq!(snap(at(403)), at(403));
    }

    #[test]
    fn held_resets_are_read_from_the_quota() {
        use sloppod_protocol::api::{BankedReset, BankedResets, Quota};
        let reset = |id: &str, expires_at: Option<i64>, clears: Option<Vec<String>>| BankedReset {
            id: id.into(),
            kind: "codex_rate_limits".into(),
            label: None,
            count: 1,
            expires_at: expires_at.map(|m| at(m).to_rfc3339()),
            clears,
            usable_now: None,
            use_requires_limit: None,
        };
        let quota = Quota {
            credential_id: Uuid::nil(),
            kind: "codex".into(),
            name: "codex".into(),
            limited: false,
            resets_at: None,
            windows: Vec::new(),
            observed_at: at(0).to_rfc3339(),
            banked_resets: Some(BankedResets {
                count: 4,
                resets: vec![
                    reset(
                        "later",
                        Some(900),
                        Some(vec!["five_hour".into(), "seven_day".into()]),
                    ),
                    reset("sooner", Some(60), None),
                    reset("never", None, None),
                    reset("gone", Some(-5), None),
                ],
                observed_at: at(0).to_rfc3339(),
            }),
        };
        assert_eq!(
            held(Some(&quota), at(0)),
            vec![held_reset(60, 1, false), held_reset(900, 1, true)]
        );
        assert!(held(None, at(0)).is_empty());
    }
    fn minutes(values: &[(i64, f64)]) -> Vec<Reading> {
        values
            .iter()
            .map(|(m, v)| (at(*m).timestamp() as f64, *v))
            .collect()
    }

    #[test]
    fn the_rate_is_the_rise_over_the_slots_held() {
        // 6% over 20 minutes with two slots held: 9% an hour each.
        let utilization = minutes(&[(0, 0.10), (10, 0.13), (20, 0.16)]);
        let slots = minutes(&[(0, 2.0), (10, 2.0), (20, 2.0)]);
        let rate = rate(&utilization, &slots).unwrap();
        assert!((rate - 0.09).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn the_rate_counts_a_session_holding_a_slot_out_of_a_turn() {
        // The 126% pace of 2026-12-05: one session held a slot from 22:38 to 22:58 and spent steadily, but was in a
        // turn for only one of those minutes, as most of its work woke it from background commands. The window rose
        // 2%: 6% an hour for the session, not the 125% the time in a turn made of it.
        let utilization = minutes(&[(0, 0.31), (7, 0.32), (14, 0.32), (20, 0.33)]);
        let slots: Vec<(i64, f64)> = (0..=20).map(|m| (m, 1.0)).collect();
        let rate = rate(&utilization, &minutes(&slots)).unwrap();
        assert!((rate - 0.06).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn a_window_that_resets_while_measured_counts_only_its_rises() {
        let utilization = minutes(&[(0, 0.95), (10, 0.98), (11, 0.0), (20, 0.03)]);
        let slots = minutes(&[(0, 1.0), (20, 1.0)]);
        let rate = rate(&utilization, &slots).unwrap();
        assert!((rate - 0.18).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn there_is_no_rate_without_enough_to_measure_by() {
        let one = minutes(&[(0, 1.0), (20, 1.0)]);
        // Too short a span.
        assert_eq!(rate(&minutes(&[(0, 0.1), (5, 0.2)]), &one), None);
        // No slot held.
        assert_eq!(
            rate(
                &minutes(&[(0, 0.1), (20, 0.2)]),
                &minutes(&[(0, 0.0), (20, 0.0)])
            ),
            None
        );
        // A slot held for 5 minutes of the 20: too little to put the whole rise on.
        assert_eq!(
            rate(
                &minutes(&[(0, 0.1), (20, 0.2)]),
                &minutes(&[(0, 0.0), (15, 1.0), (20, 1.0)])
            ),
            None
        );
        // No rise.
        assert_eq!(rate(&minutes(&[(0, 0.1), (20, 0.1)]), &one), None);
        assert_eq!(rate(&[], &one), None);
    }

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
        let unknown = Measure { need: None, ..slow };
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

    /// Readings every 30 minutes, from what each interval spent and how much the window rose in it.
    fn intervals(each: &[(f64, f64)]) -> (Vec<Reading>, Vec<Reading>) {
        let mut utilization = vec![(at(0).timestamp() as f64, 0.0)];
        let mut spent = Vec::new();
        for (i, (dollars, rise)) in each.iter().enumerate() {
            let end = at(30 * (i as i64 + 1)).timestamp() as f64;
            utilization.push((end, utilization.last().unwrap().1 + rise));
            spent.push((end, *dollars));
        }
        (utilization, spent)
    }

    #[test]
    fn the_fit_tells_the_sessions_spend_from_the_accounts_other_use() {
        // 1% a dollar, and 2% an hour from outside sloppod: 1% each half hour.
        let each: Vec<(f64, f64)> = [0.0, 2.0, 5.0, 1.0, 0.0, 4.0, 3.0, 6.0, 2.0, 0.0]
            .iter()
            .map(|dollars| (*dollars, 0.01 * dollars + 0.01))
            .collect();
        let (utilization, spent) = intervals(&each);
        let fit = fit(&utilization, &spent).unwrap();
        assert!((fit.per_dollar - 0.01).abs() < 1e-9, "{fit:?}");
        assert!((fit.baseline - 0.02).abs() < 1e-9, "{fit:?}");
        // What it was fitted over: ten half hours, and the $23 spent in them.
        assert_eq!(fit.intervals, 10);
        assert!((fit.hours - 5.0).abs() < 1e-9, "{fit:?}");
        assert!((fit.dollars - 23.0).abs() < 1e-9, "{fit:?}");

        // Readings closer together are taken half an hour at a time, and spend between them counts where it falls.
        let mut close = vec![];
        for (at, used) in &utilization {
            close.push((*at, *used));
            close.push((at + 600.0, *used));
        }
        close.pop();
        let fit = super::fit(&close, &spent).unwrap();
        assert!((fit.per_dollar - 0.01).abs() < 1e-9, "{fit:?}");

        // A negative baseline fits as none.
        let each: Vec<(f64, f64)> = [1.0, 2.0, 5.0, 1.0, 1.0, 4.0, 3.0, 6.0, 2.0, 1.0]
            .iter()
            .map(|dollars| (*dollars, (0.01 * dollars - 0.005_f64).max(0.0)))
            .collect();
        let (utilization, spent) = intervals(&each);
        let fit = super::fit(&utilization, &spent).unwrap();
        assert_eq!(fit.baseline, 0.0);
    }

    #[test]
    fn an_interval_the_window_resets_in_is_left_out_of_the_fit() {
        let each: Vec<(f64, f64)> = [0.0, 2.0, 5.0, 1.0, 0.0, 4.0, 3.0, 6.0, 2.0, 0.0]
            .iter()
            .map(|dollars| (*dollars, 0.01 * dollars + 0.01))
            .collect();
        let (mut utilization, mut spent) = intervals(&each);
        // A reset in an eleventh interval, with a lot spent in it.
        let end = at(330).timestamp() as f64;
        utilization.push((end - 60.0, 0.0));
        utilization.push((end, 0.01));
        spent.push((end, 20.0));
        let fit = fit(&utilization, &spent).unwrap();
        assert!((fit.per_dollar - 0.01).abs() < 1e-9, "{fit:?}");
    }

    #[test]
    fn there_is_no_fit_without_enough_to_go_by() {
        let fitted = |each: &[(f64, f64)]| {
            let (utilization, spent) = intervals(each);
            fit(&utilization, &spent)
        };
        // Under four hours.
        assert_eq!(fitted(&[(2.0, 0.03); 7]), None);
        // The same spend every interval: which of spend and time takes the rise can't be told.
        assert_eq!(fitted(&[(2.0, 0.03); 10]), None);
        // Next to nothing spent.
        let little: Vec<(f64, f64)> = (0..10).map(|i| ((i % 2) as f64 * 0.1, 0.01)).collect();
        assert_eq!(fitted(&little), None);
        // Spend that takes nothing.
        let free: Vec<(f64, f64)> = (0..10).map(|i| ((i % 3) as f64, 0.01)).collect();
        assert_eq!(fitted(&free), None);
    }

    #[test]
    fn a_slots_spend_is_over_the_time_slots_were_taken() {
        // Two slots for 20 minutes, then one for 10: 50 session-minutes. $5 is $6 an hour a session.
        let taken = minutes(&[(0, 2.0), (20, 1.0), (30, 1.0)]);
        let per_slot = per_slot(5.0, &taken).unwrap();
        assert!((per_slot - 6.0).abs() < 1e-9, "{per_slot}");
        assert_eq!(super::per_slot(0.0, &taken), None);
        assert_eq!(super::per_slot(5.0, &minutes(&[(0, 1.0), (5, 1.0)])), None);
    }

    #[test]
    fn the_accounts_other_use_comes_off_whats_left() {
        // 60% left over 2 hours, of which others take 10% an hour: 20% an hour for the run, at 10% a session, 2.
        let busy = Measure {
            others: Some(0.1),
            ..measure(Some(0.1))
        };
        let pace = decide(&busy, 8, 2, Some(at(-30)), at(LATER));
        assert_eq!(pace.target, Some(2));
        assert_eq!(pace.others, Some(0.1));
        // Others taking it all leave no room.
        let all = Measure {
            others: Some(0.5),
            ..busy.clone()
        };
        assert_eq!(decide(&all, 8, 0, None, at(LATER)).target, Some(0));
        // One session's room says so.
        let one = Measure {
            others: Some(0.2),
            ..busy
        };
        assert_eq!(
            decide(&one, 8, 1, Some(at(-30)), at(LATER))
                .waiting
                .as_deref(),
            Some("the window has room for 1 session")
        );
        assert_eq!(
            decide(&measure(Some(0.1)), 8, 0, None, at(LATER)).others,
            None
        );
    }

    #[test]
    fn the_accounts_other_sessions_are_projected_by_what_they_spent_over_a_window() {
        // A pass of 2026-12-06 just after the window reset: the other sessions had spent $8.55 over the last 30
        // minutes, which as their pace for the five hours left (0.196 an hour) left room for none. Over the window
        // they took about 0.11 an hour; here they spent $53 over the last five hours, the $8.55 of them the last.
        let now: DateTime<Utc> = "2026-12-06T13:10:34Z".parse().unwrap();
        let ago = |minutes: i64| (now - Duration::minutes(minutes)).timestamp() as f64;
        let (account, run, other) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let spent = [
            Spent {
                session: Some(other),
                account: Some(account),
                endpoint: None,
                steps: vec![(ago(200), 44.45), (ago(10), 8.55)],
            },
            // The run's own count over the last 30 minutes only.
            Spent {
                session: Some(run),
                account: Some(account),
                endpoint: None,
                steps: vec![(ago(60), 5.0), (ago(5), 1.0)],
            },
            Spent {
                session: Some(Uuid::now_v7()),
                account: Some(Uuid::now_v7()),
                endpoint: None,
                steps: vec![(ago(5), 100.0)],
            },
        ];
        let (own, others_spent) = split_spent(&spent, &HashSet::from([run]), account, now);
        assert!((own - 1.0).abs() < 1e-9, "{own}");
        assert!((others_spent - 53.0).abs() < 1e-9, "{others_spent}");
        let fit = Fit {
            per_dollar: 0.0110,
            baseline: 0.0074,
            intervals: 0,
            hours: 0.0,
            dollars: 0.0,
        };
        let projected = others(&fit, others_spent);
        assert!((projected - 0.124).abs() < 1e-3, "{projected}");
        let measure = |others| Measure {
            now,
            used: 0.0,
            resets_at: Some("2026-12-06T18:10:00Z".parse().unwrap()),
            limited: false,
            rate: Some(0.086),
            others: Some(others),
            need: None,
            held: Vec::new(),
            resets_held: 0,
            basis: Basis::default(),
        };
        let pace = decide(&measure(projected), 2, 0, None, now + WINDOW * 2);
        assert_eq!(pace.target, Some(1));
        assert_eq!(pace.waiting, None);
        assert_eq!(pace.others, Some(projected));
        // As the last 30 minutes projected it.
        assert_eq!(
            decide(&measure(0.196), 2, 0, None, now + WINDOW * 2).target,
            Some(0)
        );
    }

    #[test]
    fn a_rate_over_a_sessions_first_minutes_leans_on_the_finished_sessions() {
        // A pass of 2026-12-06: the run's session had spent $2.39 over 0.17 slot-hours, reading itself in, which by
        // the fit is 0.155 an hour; its finished sessions took 0.016 each over 0.31 hours, 0.052 an hour. By the live
        // rate alone the window had room for none.
        let now: DateTime<Utc> = "2026-12-06T14:29:28Z".parse().unwrap();
        let live = 0.0108 * 2.39 / 0.17;
        let (rate, by) = leaned(live, 0.17, Some(0.016 / 0.31));
        assert_eq!(by, "blend");
        assert!((0.05..0.10).contains(&rate), "{rate}");
        let measure = |rate| Measure {
            now,
            used: 0.20,
            resets_at: Some("2026-12-06T18:10:00Z".parse().unwrap()),
            limited: false,
            rate: Some(rate),
            others: Some(0.144),
            need: Some(0.016),
            held: Vec::new(),
            resets_held: 0,
            basis: Basis::default(),
        };
        let at = now - Duration::minutes(15);
        assert!(decide(&measure(rate), 2, 1, Some(at), now + WINDOW).target >= Some(1));
        assert_eq!(
            decide(&measure(live), 2, 1, Some(at), now + WINDOW).target,
            Some(0)
        );
        // With the whole of the last 30 minutes measured, or nothing finished to lean on, the live rate is the rate.
        assert_eq!(leaned(live, 0.5, Some(0.05)), (live, "spend"));
        assert_eq!(leaned(live, 0.17, None), (live, "spend"));
    }

    #[test]
    fn with_too_little_slot_time_to_measure_a_fitted_run_keeps_a_rate() {
        // Passes of 2026-12-06: at 13:28:34 the run had a rate of 0.066 and the window room for none; a minute later,
        // with no slot held, it had no rate, and would have started up to two.
        let now: DateTime<Utc> = "2026-12-06T13:29:34Z".parse().unwrap();
        assert_eq!(
            spend_rate(None, 0.1, None, Some(0.066)),
            Some((0.066, "last"))
        );
        assert_eq!(
            spend_rate(None, 0.1, Some(0.05), Some(0.066)),
            Some((0.05, "finished"))
        );
        assert_eq!(spend_rate(None, 0.1, None, None), None);
        assert_eq!(
            spend_rate(Some(0.1), 0.5, Some(0.05), Some(0.066)),
            Some((0.1, "spend"))
        );
        let measure = |rate| Measure {
            now,
            used: 0.08,
            resets_at: Some("2026-12-06T18:10:00Z".parse().unwrap()),
            limited: false,
            rate,
            others: Some(0.364),
            need: None,
            held: Vec::new(),
            resets_held: 0,
            basis: Basis::default(),
        };
        let pace = decide(&measure(Some(0.066)), 2, 0, None, now + WINDOW * 2);
        assert_eq!(pace.target, Some(0));
        assert_eq!(pace.waiting_for, Some("room"));
        assert_eq!(own_rate(&pace), Some(0.066));
        // A last rate by the account's whole rise counts its other use already: with the fitted others on top it
        // would count twice, so it isn't gone by.
        let by_slots = Pace {
            others: None,
            ..pace
        };
        assert_eq!(own_rate(&by_slots), None);
        assert_eq!(
            decide(&measure(None), 2, 0, None, now + WINDOW * 2).waiting_for,
            None
        );
    }

    #[test]
    fn the_finished_sessions_rate_is_over_those_with_both_spend_and_slot_time() {
        let (both, no_slot_time, no_spend, other) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        let finished = [
            (both, 1800.0),
            (no_slot_time, 0.0),
            (no_spend, 36000.0),
            (other, 3600.0),
        ];
        let totals = HashMap::from([(both, 1.5), (no_slot_time, 4.0), (other, 1.5)]);
        // $3 over an hour and a half: neither the $4 with no slot time nor the 10 hours with no spend counts.
        let per_slot = paired_per_slot(&finished, &totals).unwrap();
        assert!((per_slot - 2.0).abs() < 1e-9, "{per_slot}");
        assert_eq!(paired_per_slot(&finished[1..3], &totals), None);
        assert_eq!(paired_per_slot(&[], &totals), None);
    }

    #[test]
    fn a_pass_is_recorded_whole() {
        use opentelemetry::Value;
        let run = a_run();
        let (pass, session, item) = a_full_pass();
        let recorded = event(&run, &pass).attributes();
        let at_ = |key: &str| {
            recorded
                .get(key)
                .unwrap_or_else(|| panic!("no {key}"))
                .clone()
        };
        // What it measured and what from.
        assert_eq!(at_("sloppod.pace.used"), Value::F64(0.4));
        assert_eq!(at_("sloppod.pace.rate_by"), Value::from("spend"));
        assert_eq!(at_("sloppod.pace.need_from"), Value::from("run_spend"));
        assert_eq!(at_("sloppod.pace.fit.intervals"), Value::I64(10));
        assert_eq!(at_("sloppod.pace.fit.dollars"), Value::F64(23.0));
        assert_eq!(at_("sloppod.pace.fit.at"), Value::from(at(-5).to_rfc3339()));
        assert_eq!(at_("sloppod.pace.per_slot"), Value::F64(2.0));
        assert_eq!(at_("sloppod.pace.finished_per_slot"), Value::F64(1.5));
        assert_eq!(at_("sloppod.pace.others_spent"), Value::F64(0.5));
        // The decision it acted on: 60% left over 2 hours less 3% an hour for the others is 27% an hour, 3 sessions.
        assert_eq!(at_("sloppod.pace.taken"), Value::I64(1));
        assert_eq!(at_("sloppod.pace.target"), Value::I64(3));
        assert_eq!(at_("sloppod.pace.others"), Value::F64(0.03));
        assert_eq!(at_("sloppod.pace.need"), Value::F64(0.05));
        assert!(!recorded.contains_key("sloppod.pace.waiting"));
        // What it did, and how it stands after.
        assert_eq!(
            at_("sloppod.pace.started"),
            Value::from(format!("{session}:{item}"))
        );
        assert_eq!(at_("sloppod.pace.then_taken"), Value::I64(2));
        assert_eq!(at_("sloppod.pace.waiting_for"), Value::from("add_every"));
        assert_eq!(at_("sloppod.pace.ended"), Value::Bool(false));
        assert_eq!(
            at_("sloppod.autopilot.run.id"),
            Value::from(run.id.to_string())
        );
    }

    #[test]
    fn a_pass_says_why_it_started_nothing_more() {
        let mut pass = Pass::default();
        assert_eq!(pass.waiting_for(), "unpaced");
        pass.error = Some("the database is gone".into());
        assert_eq!(pass.waiting_for(), "failed");
        let mut pass = Pass {
            measure: Some(measure(None)),
            ..Default::default()
        };
        assert_eq!(pass.waiting_for(), "draining");
        pass.unmeasurable(1, "the deployment has no metrics query API".into());
        assert_eq!(pass.waiting_for(), "unmeasurable");
        assert_eq!(
            pass.decisions[0].pace.waiting.as_deref(),
            Some("the deployment has no metrics query API")
        );
        // A pass that decided to add a session and then failed to, failed.
        let (mut pass, _, _) = a_full_pass();
        pass.decisions.truncate(1);
        pass.started.clear();
        assert_eq!(pass.waiting_for(), "none");
        // One with room that found nothing it may start says so, with what it waits on.
        let item = Uuid::now_v7();
        pass.nothing_ready = Some(vec![super::super::Waiting {
            item_id: item,
            title: "unmarked".into(),
            on: "owner".into(),
            session_id: None,
            until: None,
        }]);
        assert_eq!(pass.waiting_for(), "nothing_ready");
        let recorded = event(&a_run(), &pass).attributes();
        assert_eq!(
            recorded["sloppod.pace.waiting_for"],
            opentelemetry::Value::from("nothing_ready")
        );
        assert_eq!(
            recorded["sloppod.pace.waiting_on"],
            opentelemetry::Value::from(format!("{item}:owner"))
        );
        assert_eq!(
            Pass {
                nothing_ready: Some(Vec::new()),
                ..Default::default()
            }
            .waiting_for(),
            "nothing_ready",
            "unpaced too"
        );
        pass.error = Some("waking session: the pod is gone".into());
        assert_eq!(pass.waiting_for(), "failed");
        assert_eq!(
            event(&a_run(), &pass).attributes()["sloppod.pace.error"],
            opentelemetry::Value::from("waking session: the pod is gone")
        );
    }

    #[tokio::test]
    async fn what_sessions_spent_is_each_series_steps_up() {
        let account = Uuid::now_v7();
        let session = Uuid::now_v7();
        let since = Uuid::now_v7();
        let base = query_api(vec![
            series(
                json!({"__name__": "claude_code.cost.usage", "sloppod.session.id": session.to_string(), "sloppod.credential.id": account.to_string(), "model": "opus"}),
                &[(0, 1.0), (10, 1.5), (20, 0.25), (30, 1.0)],
            ),
            series(
                json!({"__name__": "claude_code_cost_usage_USD_total", "sloppod_session_id": session.to_string(), "model": "haiku"}),
                &[(0, 0.0), (30, 0.5)],
            ),
            // Spent since the reading before, each; the first, before the start, isn't counted.
            series(
                json!({"__name__": "claude_code.cost.usage", "sloppod.session.id": since.to_string(), "sloppod.credential.id": account.to_string(), "sloppod.temporality": "delta"}),
                &[(0, 9.0), (10, 0.5), (30, 0.25)],
            ),
            series(
                json!({"__name__": "sloppod_quota_utilization_ratio", "sloppod_credential_id": account.to_string(), "sloppod_quota_window": "five_hour"}),
                &[(0, 0.5)],
            ),
        ])
        .await;
        let http = reqwest::Client::new();
        let query = Query {
            http: &http,
            base: &base,
        };
        let mut spent = query.spent(None, at(0), at(30)).await.unwrap();
        let deltas = spent.iter().position(|s| s.session == Some(since)).unwrap();
        let deltas = spent.remove(deltas);
        assert_eq!(deltas.account, Some(account));
        assert_eq!(deltas.steps, minutes(&[(10, 0.5), (30, 0.25)]));
        spent.sort_by_key(|s| s.account.is_none());
        assert_eq!(spent.len(), 2);
        assert_eq!(spent[0].session, Some(session));
        assert_eq!(spent[0].account, Some(account));
        // The process started over after 1.5: its 0.25 since counts.
        assert_eq!(
            spent[0].steps,
            minutes(&[(10, 0.5), (20, 0.25), (30, 0.75)])
        );
        assert_eq!(spent[0].total(), 1.5);
        assert_eq!(spent[1].account, None);
        assert_eq!(spent[1].total(), 0.5);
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
                json!({"__name__": "sloppod_autopilot_slots_taken", "sloppod_credential_id": id}),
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
                json!({"__name__": "sloppod.autopilot.slots_taken", "sloppod.credential.id": id}),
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
    async fn the_fit_leaves_out_the_time_before_spend_carried_its_account() {
        let account = Uuid::now_v7();
        let session = Uuid::now_v7().to_string();
        // For ten hours the sessions' spend carried no account, $3 each half hour, as the window rose 3% with it.
        // Then it did: 1% a dollar and 2% an hour from outside sloppod. Counting the hours before would read their rise
        // as use outside sloppod.
        let mut utilization: Vec<(i64, f64)> =
            (0..=20).map(|i| (30 * i, 0.03 * i as f64)).collect();
        let unlabelled: Vec<(i64, f64)> = (0..=20).map(|i| (30 * i, 3.0 * i as f64)).collect();
        let (mut used, mut total, mut labelled) = (0.6, 0.0, vec![(600, 0.0)]);
        for (i, dollars) in [0.0, 2.0, 5.0, 1.0, 0.0, 4.0, 3.0, 6.0, 2.0, 0.0, 3.0, 1.0]
            .into_iter()
            .enumerate()
        {
            let end = 600 + 30 * (i as i64 + 1);
            used += 0.01 * dollars + 0.01;
            total += dollars;
            utilization.push((end, used));
            labelled.push((end, total));
        }
        let base = query_api(vec![
            series(
                json!({"__name__": "sloppod.quota.utilization", "sloppod.credential.id": account.to_string(), "sloppod.quota.window": "five_hour"}),
                &utilization,
            ),
            series(
                json!({"__name__": "claude_code.cost.usage", "sloppod.session.id": session}),
                &unlabelled,
            ),
            series(
                json!({"__name__": "claude_code.cost.usage", "sloppod.session.id": session, "sloppod.credential.id": account.to_string()}),
                &labelled,
            ),
        ])
        .await;
        let http = reqwest::Client::new();
        let query = Query {
            http: &http,
            base: &base,
        };
        let fit = query.fitted(account, at(1000)).await.unwrap().fit.unwrap();
        assert!((fit.per_dollar - 0.01).abs() < 1e-9, "{fit:?}");
        assert!((fit.baseline - 0.02).abs() < 1e-9, "{fit:?}");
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
