//! What's left of each inference credential's usage limits (#140): reading reports of them, and keeping them. The
//! runtime's `quota` takes the reports in and tells whoever follows quotas.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sloppod_protocol::api::{Quota, QuotaStatus, QuotaWindow};
use sqlx::PgPool;
use sqlx::types::Json;
use uuid::Uuid;

/// How long a limit whose reset nobody reported lasts: after it, the credential is tried again (#251, #252).
pub const PROBE_AFTER: Duration = Duration::minutes(30);

/// What one report says about a credential's limits.
#[derive(Debug, PartialEq)]
pub struct Observation {
    /// When the report came; an older one never replaces what a newer one said.
    pub observed_at: DateTime<Utc>,
    pub limited: bool,
    pub resets_at: Option<DateTime<Utc>>,
    /// The windows it reports; others keep what was last reported of them.
    pub windows: BTreeMap<String, Window>,
    /// The resets of its limits the credential holds, if the report says; otherwise they stay as they were.
    pub banked: Option<Banked>,
}

/// Resets of its limits a credential holds, to use when it chooses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Banked {
    /// How many it holds; `resets` lists them where the provider said, so it may be shorter.
    pub count: u32,
    pub resets: Vec<BankedReset>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BankedReset {
    pub id: String,
    pub kind: String,
    pub label: Option<String>,
    pub count: u32,
    pub expires_at: Option<DateTime<Utc>>,
    pub clears: Option<Vec<String>>,
    pub usable_now: Option<bool>,
    pub use_requires_limit: Option<bool>,
}

/// Banked resets as kept, with when they were read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct KeptBanked {
    #[serde(flatten)]
    banked: Banked,
    observed_at: DateTime<Utc>,
}

impl KeptBanked {
    /// As they stand at `now`: those that have expired are gone. `None` once none are left.
    fn at(self, now: DateTime<Utc>) -> Option<sloppod_protocol::api::BankedResets> {
        let (expired, resets): (Vec<_>, Vec<_>) = self
            .banked
            .resets
            .into_iter()
            .partition(|reset| reset.expires_at.is_some_and(|at| at <= now));
        let count = self
            .banked
            .count
            .saturating_sub(expired.iter().map(|reset| reset.count).sum());
        (count > 0).then(|| sloppod_protocol::api::BankedResets {
            count,
            resets: resets
                .into_iter()
                .map(|r| sloppod_protocol::api::BankedReset {
                    id: r.id,
                    kind: r.kind,
                    label: r.label,
                    count: r.count,
                    expires_at: r.expires_at.map(|at| at.to_rfc3339()),
                    clears: r.clears,
                    usable_now: r.usable_now,
                    use_requires_limit: r.use_requires_limit,
                })
                .collect(),
            observed_at: self.observed_at.to_rfc3339(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub utilization: Option<f64>,
    pub resets_at: Option<DateTime<Utc>>,
    pub status: QuotaStatus,
    /// For one of [`MODEL_WINDOWS`], whether the report said its model's requests are refused ([`QuotaWindow::refused`])
    /// or run: only a report whose limiting window it is says. `None` when the report didn't, as one from another
    /// model's request that only lists it; a refusal kept before stays then ([`merge`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<bool>,
}

/// A window as kept, with when it was reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    window: Window,
    observed_at: DateTime<Utc>,
    /// When it started over before its reset, while its `resets_at` stays what it was then: see [`started`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<DateTime<Utc>>,
    /// When a report last said whether its model runs (`window.refused`), which a report that doesn't say leaves be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_at: Option<DateTime<Utc>>,
}

/// How long a window lasts, from its name: Claude's (`five_hour`, `seven_day` and the weekly ones named after it, such
/// as `seven_day_opus`) and the names [`window_name`] gives ChatGPT's. `None` for a name it can't tell.
pub fn window_length(name: &str) -> Option<Duration> {
    if name.starts_with("five_hour") {
        return Some(Duration::hours(5));
    }
    if name.starts_with("seven_day") {
        return Some(Duration::days(7));
    }
    let (n, unit) = name.split_once('_')?;
    let n: i64 = n.parse().ok()?;
    match unit {
        "day" => Duration::try_days(n),
        "hour" => Duration::try_hours(n),
        "minute" => Duration::try_minutes(n),
        _ => None,
    }
}

/// How far a window's utilization has to fall for it to have started over: providers report whole percents or
/// finer, and within a window it only rises.
const FALL: f64 = 0.005;

/// When a window that `kept` said was used as far as it was, and a report at `at` says is `now`, started, if not at its
/// reset less its length, and whether it just started over before its reset. A window whose utilization falls
/// before its `resets_at` has passed started over early: at `at` if its `resets_at` stays the same (Claude's weekly
/// window has), or, if that moved too (ChatGPT's), at its new reset less the window's length, as long as that isn't
/// after `at`. A start kept stays while the reset does; a reset that moved without a fall (ChatGPT's moves by hours
/// while a login is idle) carries the window's use with it, so it's the same window, starting at its reset less its
/// length.
fn started(
    name: &str,
    kept: Option<&Kept>,
    now: &Window,
    at: DateTime<Utc>,
) -> (Option<DateTime<Utc>>, bool) {
    let Some(kept) = kept else {
        return (None, false);
    };
    let same_reset = match (kept.window.resets_at, now.resets_at) {
        (Some(was), Some(is)) => (was - is).num_seconds().abs() <= 60,
        (was, is) => was == is,
    };
    let before_reset = kept.window.resets_at.is_none_or(|reset| reset > at);
    let fell = matches!(
        (kept.window.utilization, now.utilization),
        (Some(was), Some(is)) if was - is >= FALL - 1e-9
    );
    if fell && before_reset {
        let start = match (same_reset, now.resets_at, window_length(name)) {
            (false, Some(reset), Some(length)) => reset
                .checked_sub_signed(length)
                .map_or(at, |start| start.min(at)),
            _ => at,
        };
        return (Some(start), true);
    }
    (kept.started_at.filter(|_| same_reset), false)
}

/// Where a window is heading at its reset, at the pace it has been used since it started.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Projection {
    /// How much of it would be used at its reset, at that pace: over 1 when it runs out before.
    pub at_reset: f64,
    /// When it runs out at that pace, if that's before its reset.
    pub runs_out_at: Option<DateTime<Utc>>,
}

/// How far into a window a projection starts: before that, a burst of use reads as the pace of the week. A
/// 28th is six hours of a week, when the dashboard's week's pace starts too.
const PROJECTED_AFTER: i32 = 28;

/// Where a window that started at `started_at` and resets at `resets_at` is heading, `used` as far as it is at `now`: a
/// straight line from its start, as the dashboard's week's pace draws. `None` in its first [`PROJECTED_AFTER`]th,
/// once it has run out, or without a reset to project to.
pub fn project(
    used: f64,
    started_at: DateTime<Utc>,
    resets_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<Projection> {
    let length = (resets_at - started_at).as_seconds_f64();
    let elapsed = (now - started_at).as_seconds_f64();
    if length <= 0.0 || now >= resets_at || elapsed < length / f64::from(PROJECTED_AFTER) {
        return None;
    }
    if used >= 1.0 {
        return None;
    }
    let at_reset = used * length / elapsed;
    let runs_out_at = (at_reset > 1.0)
        .then(|| {
            started_at.checked_add_signed(Duration::milliseconds((elapsed / used * 1000.0) as i64))
        })
        .flatten();
    Some(Projection {
        at_reset,
        runs_out_at,
    })
}

fn epoch(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(value.as_i64()?, 0)
}

fn claude_status(status: &str) -> Option<QuotaStatus> {
    match status {
        "allowed" => Some(QuotaStatus::Allowed),
        "allowed_warning" => Some(QuotaStatus::Warning),
        "rejected" => Some(QuotaStatus::Rejected),
        _ => None,
    }
}

/// A window's status where the report gives none.
fn status_of(utilization: Option<f64>) -> QuotaStatus {
    if utilization.is_some_and(|u| u >= 1.0) {
        QuotaStatus::Rejected
    } else {
        QuotaStatus::Allowed
    }
}

/// Claude Code's rate-limit info (`_meta["_claude/rateLimit"]` of a `usage_update`): its top-level fields are about
/// the window that's limiting now, and newer versions report every window in `unifiedWindows`.
pub fn from_claude(info: &Value, observed_at: DateTime<Utc>) -> Option<Observation> {
    let status = claude_status(info["status"].as_str()?)?;
    let mut windows = BTreeMap::new();
    for (name, window) in info["unifiedWindows"].as_object().into_iter().flatten() {
        let utilization = window["utilization"].as_f64();
        windows.insert(
            name.clone(),
            Window {
                utilization,
                resets_at: epoch(&window["resetsAt"]),
                status: window["status"]
                    .as_str()
                    .and_then(claude_status)
                    .unwrap_or_else(|| status_of(utilization)),
                refused: None,
            },
        );
    }
    let limiting = info["rateLimitType"].as_str();
    if let Some(name) = limiting
        && (info["utilization"].is_number() || status == QuotaStatus::Rejected)
    {
        let window = windows.entry(name.to_owned()).or_insert(Window {
            utilization: info["utilization"].as_f64(),
            resets_at: None,
            status,
            refused: None,
        });
        window.resets_at = window.resets_at.or_else(|| epoch(&info["resetsAt"]));
    }
    let shared_reset = windows
        .iter()
        .filter(|(name, w)| is_shared(name) && w.status == QuotaStatus::Rejected)
        .map(|(_, w)| w.resets_at)
        .max();
    let model_window = limiting.filter(|name| window_model(name).is_some());
    if let Some(window) = model_window.and_then(|name| windows.get_mut(name)) {
        window.refused = Some(status == QuotaStatus::Rejected);
    }
    let (limited, resets_at) = match model_window {
        _ if status != QuotaStatus::Rejected => (false, None),
        Some(_) => (shared_reset.is_some(), shared_reset.flatten()),
        None => (true, epoch(&info["resetsAt"])),
    };
    Some(Observation {
        banked: None,
        observed_at,
        limited,
        resets_at,
        windows,
    })
}

/// Whether a window counts the account's included use of every model: not one model's, nor the usage credits
/// (`overage`) spent past them.
fn is_shared(window: &str) -> bool {
    window != "overage" && window_model(window).is_none()
}

/// Claude's weekly windows that count one model's use alone, and that model: when one runs out, the model's requests
/// are refused (Fable's with `model_requires_usage_credits`) while other models' still run, so it doesn't limit the
/// account.
const MODEL_WINDOWS: [(&str, &str); 3] = [
    ("seven_day_opus", "opus"),
    ("seven_day_sonnet", "sonnet"),
    ("seven_day_overage_included", "fable"),
];

/// The model a window counts the use of alone, if it's one of [`MODEL_WINDOWS`].
pub fn window_model(window: &str) -> Option<&'static str> {
    MODEL_WINDOWS
        .iter()
        .find(|(name, _)| *name == window)
        .map(|(_, model)| *model)
}

/// A credential can't serve a session's model now; until when, if known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit {
    pub resets_at: Option<DateTime<Utc>>,
}

/// Whether a credential, as its quota stands, can't serve `model` now: it's limited, or a window counting that model
/// alone has run out. A session on the agent's default model (`None`) counts every model's window, since the default
/// may be any of them.
pub fn limit_for(quota: &Quota, model: Option<&str>) -> Option<Limit> {
    let parse = |at: Option<&str>| at.and_then(|at| at.parse().ok());
    if quota.limited {
        return Some(Limit {
            resets_at: parse(quota.resets_at.as_deref()),
        });
    }
    let model = model.map(str::to_ascii_lowercase);
    quota
        .windows
        .iter()
        .filter(|w| w.refused)
        .filter(|w| {
            window_model(&w.window)
                .is_some_and(|counted| model.as_deref().is_none_or(|m| m.contains(counted)))
        })
        .map(|w| Limit {
            resets_at: parse(w.resets_at.as_deref()),
        })
        .max_by_key(|limit| limit.resets_at)
}

/// A window's name from its length: the session and weekly limits by the names Claude's have.
fn window_name(seconds: i64) -> String {
    match seconds {
        18_000 => "five_hour".into(),
        604_800 => "seven_day".into(),
        s if s % 86_400 == 0 => format!("{}_day", s / 86_400),
        s if s % 3_600 == 0 => format!("{}_hour", s / 3_600),
        s => format!("{}_minute", s / 60),
    }
}

/// ChatGPT's usage report for a login (`/wham/usage`): `None` for one without limits, and an error for a report this
/// doesn't recognise, which is better ignored than taken for one that says the login isn't limited.
pub fn from_codex(usage: &Value, now: DateTime<Utc>) -> Result<Option<Observation>, String> {
    let limit = match usage.get("rate_limit") {
        Some(Value::Null) => return Ok(None),
        Some(limit) if limit.is_object() => limit,
        _ => return Err("the report has no `rate_limit`".into()),
    };
    let (Some(allowed), Some(reached)) =
        (limit["allowed"].as_bool(), limit["limit_reached"].as_bool())
    else {
        return Err("`rate_limit` doesn't say whether the limit is reached".into());
    };
    let mut windows = BTreeMap::new();
    for key in ["primary_window", "secondary_window"] {
        let window = &limit[key];
        if window.is_null() {
            continue;
        }
        let (Some(used), Some(seconds)) = (
            window["used_percent"].as_f64(),
            window["limit_window_seconds"].as_i64(),
        ) else {
            return Err(format!(
                "`{key}` has no `used_percent` or `limit_window_seconds`"
            ));
        };
        let resets_at = epoch(&window["reset_at"])
            .or_else(|| {
                window["reset_after_seconds"]
                    .as_i64()
                    .map(|s| now + Duration::seconds(s))
            })
            .ok_or_else(|| format!("`{key}` doesn't say when it resets"))?;
        let utilization = used / 100.0;
        windows.insert(
            window_name(seconds),
            Window {
                utilization: Some(utilization),
                resets_at: Some(resets_at),
                status: status_of(Some(utilization)),
                refused: None,
            },
        );
    }
    let limited = reached || !allowed;
    let resets_at = windows
        .values()
        .filter(|w| w.status == QuotaStatus::Rejected)
        .filter_map(|w| w.resets_at)
        .max();
    Ok(Some(Observation {
        banked: Some(Banked {
            count: codex_banked_count(usage),
            resets: Vec::new(),
        }),
        observed_at: now,
        limited,
        resets_at: resets_at.filter(|_| limited),
        windows,
    }))
}

/// How many resets of its limits ChatGPT's usage report says a login holds (`rate_limit_reset_credits`): none for a
/// report without them or that says it in a way this doesn't recognise, as the report's limits stand either way.
fn codex_banked_count(usage: &Value) -> u32 {
    usage["rate_limit_reset_credits"]["available_count"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0)
}

/// ChatGPT's list of a login's resets (`/wham/rate-limit-reset-credits`): those it can use now. `windows` are the
/// login's, which a `codex_rate_limits` reset refills all of. An error for a list this doesn't recognise.
pub fn from_codex_resets(list: &Value, windows: &[String]) -> Result<Vec<BankedReset>, String> {
    let credits = list["credits"]
        .as_array()
        .ok_or("the list has no `credits`")?;
    let mut resets = Vec::new();
    for credit in credits {
        let (Some(id), Some(kind), Some(status)) = (
            credit["id"].as_str(),
            credit["reset_type"].as_str(),
            credit["status"].as_str(),
        ) else {
            return Err("a credit has no `id`, `reset_type` or `status`".into());
        };
        if status != "available" {
            continue;
        }
        let expires_at = match &credit["expires_at"] {
            Value::Null => None,
            Value::String(at) => Some(
                DateTime::parse_from_rfc3339(at)
                    .map_err(|e| format!("credit `{id}`'s `expires_at`: {e}"))?
                    .to_utc(),
            ),
            _ => return Err(format!("credit `{id}`'s `expires_at` isn't a time")),
        };
        resets.push(BankedReset {
            id: id.to_owned(),
            kind: kind.to_owned(),
            label: credit["title"].as_str().map(str::to_owned),
            count: 1,
            expires_at,
            clears: (kind == "codex_rate_limits" && !windows.is_empty()).then(|| windows.to_vec()),
            usable_now: None,
            use_requires_limit: None,
        });
    }
    Ok(resets)
}

/// What's kept of a credential's quota.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct State {
    limited: bool,
    resets_at: Option<DateTime<Utc>>,
    windows: Json<BTreeMap<String, Kept>>,
    observed_at: DateTime<Utc>,
    banked_resets: Option<Json<KeptBanked>>,
}

/// When a limit ends: at its reset, or, when nobody said when that is, [`PROBE_AFTER`] after it was reported, when
/// the credential is tried again.
fn limit_ends(
    limited: bool,
    resets_at: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match resets_at {
        None if limited => Some(observed_at + PROBE_AFTER),
        known => known,
    }
}

impl State {
    fn limited_at(&self, now: DateTime<Utc>) -> bool {
        self.limited
            && limit_ends(self.limited, self.resets_at, self.observed_at)
                .is_none_or(|end| end > now)
    }
}

/// A report over what's kept: it replaces only what no newer report has said, whatever order they arrive in. Says too
/// which windows it found started over before their reset ([`started`]).
fn merge(mut state: State, observation: &Observation) -> (State, Vec<String>) {
    let mut started_over = Vec::new();
    let at = observation.observed_at;
    if at >= state.observed_at {
        state.limited = observation.limited;
        state.resets_at = observation.resets_at;
        state.observed_at = at;
    }
    for (name, window) in &observation.windows {
        let kept = state.windows.get(name);
        let said = window.refused.map(|refused| (refused, at));
        let carried = kept
            .filter(|kept| kept.window.resets_at == window.resets_at)
            .and_then(|kept| {
                Some((
                    kept.window.refused?,
                    kept.refused_at.unwrap_or(kept.observed_at),
                ))
            });
        let refusal = match (said, carried) {
            (Some(said), Some(carried)) => Some(if said.1 >= carried.1 { said } else { carried }),
            (said, carried) => said.or(carried),
        };
        if kept.is_none_or(|kept| at >= kept.observed_at) {
            let (started_at, early) = started(name, kept, window, at);
            if early {
                started_over.push(name.clone());
            }
            let refusal = if early { said } else { refusal };
            state.windows.insert(
                name.clone(),
                Kept {
                    window: Window {
                        refused: refusal.map(|(refused, _)| refused),
                        ..window.clone()
                    },
                    observed_at: at,
                    started_at,
                    refused_at: refusal.map(|(_, at)| at),
                },
            );
        } else if let Some(kept) = state.windows.get_mut(name)
            && kept.window.resets_at == window.resets_at
            && said.is_some()
            && refusal == said
        {
            kept.window.refused = said.map(|(refused, _)| refused);
            kept.refused_at = Some(at);
        }
    }
    if let Some(banked) = &observation.banked
        && state
            .banked_resets
            .as_ref()
            .is_none_or(|kept| at >= kept.observed_at)
    {
        state.banked_resets = Some(Json(KeptBanked {
            banked: banked.clone(),
            observed_at: at,
        }));
    }
    (state, started_over)
}

/// Keeps what a report says of a credential's limits, merged with what's kept under the row's lock, so concurrent
/// reports can't undo each other. Says whether that started its limit (`Some(true)`) or ended it (`Some(false)`).
pub async fn store(
    db: &PgPool,
    credential: Uuid,
    observation: &Observation,
) -> sqlx::Result<Option<bool>> {
    store_under(db, None, credential, observation)
        .await
        .map(|stored| stored.limit)
}

/// What keeping a report changed.
#[derive(Debug, Default, PartialEq)]
pub struct Stored {
    /// Whether it started the credential's limit (`Some(true)`) or ended it (`Some(false)`).
    pub limit: Option<bool>,
    /// The windows it found started over before their reset, which no reset passing announces.
    pub started_over: Vec<String>,
}

/// [`store`], by a polling job's run under `lease`: kept only while the lease holds, checked in the same transaction, so
/// a replica that lost the job keeps nothing (ADR 38).
pub async fn store_under(
    db: &PgPool,
    lease: Option<&sloppod_db::jobs::Lease>,
    credential: Uuid,
    observation: &Observation,
) -> sqlx::Result<Stored> {
    let mut tx = db.begin().await?;
    if let Some(lease) = lease
        && !lease.fence(&mut tx).await?
    {
        return Ok(Stored::default());
    }
    // An empty row older than any report, so a credential's first two reports lock the same row too.
    sqlx::query(
        "insert into credential_quotas (credential_id, limited, windows, observed_at) \
         values ($1, false, '{}', to_timestamp(0)) on conflict (credential_id) do nothing",
    )
    .bind(credential)
    .execute(&mut *tx)
    .await?;
    let current: State = sqlx::query_as(
        "select limited, resets_at, windows, observed_at, banked_resets from credential_quotas where credential_id = $1 \
         for update",
    )
    .bind(credential)
    .fetch_one(&mut *tx)
    .await?;
    let at = observation.observed_at;
    let was = current.limited_at(at);
    let (state, started_over) = merge(current, observation);
    let is = state.limited_at(at);
    sqlx::query(
        "update credential_quotas set limited = $2, resets_at = $3, windows = $4, observed_at = $5, \
         banked_resets = $6 where credential_id = $1",
    )
    .bind(credential)
    .bind(state.limited)
    .bind(state.resets_at)
    .bind(&state.windows)
    .bind(state.observed_at)
    .bind(&state.banked_resets)
    .execute(&mut *tx)
    .await?;
    plan_resets(&mut tx, credential, &state).await?;
    tx.commit().await?;
    Ok(Stored {
        limit: (was != is).then_some(is),
        started_over,
    })
}

#[derive(sqlx::FromRow)]
struct QuotaRow {
    credential_id: Uuid,
    kind: String,
    name: String,
    limited: bool,
    resets_at: Option<DateTime<Utc>>,
    windows: Json<BTreeMap<String, Kept>>,
    observed_at: DateTime<Utc>,
    banked_resets: Option<Json<KeptBanked>>,
}

impl QuotaRow {
    /// As it stands at `now`: a limit whose reset has passed is over, and a window that has reset since is unused.
    fn into_quota(self, now: DateTime<Utc>) -> Quota {
        let over = |at: Option<DateTime<Utc>>| at.is_some_and(|at| at <= now);
        // A limit whose reset isn't known reads as resetting when it's tried again, and a wait for it ends then too.
        let resets_at = limit_ends(self.limited, self.resets_at, self.observed_at);
        let (limited, resets_at) = if over(resets_at) {
            (false, None)
        } else {
            (self.limited, resets_at)
        };
        Quota {
            credential_id: self.credential_id,
            kind: self.kind,
            name: self.name,
            limited,
            resets_at: resets_at.map(|at| at.to_rfc3339()),
            windows: self
                .windows
                .0
                .into_iter()
                .map(|(window, kept)| {
                    let w = kept.window;
                    // Like a limit, a refusal whose reset isn't known lifts when it's tried again.
                    let refused = w.refused == Some(true)
                        && (w.resets_at.is_some()
                            || kept.refused_at.unwrap_or(kept.observed_at) + PROBE_AFTER > now);
                    if over(w.resets_at) {
                        QuotaWindow {
                            window,
                            utilization: Some(0.0),
                            resets_at: None,
                            status: QuotaStatus::Allowed,
                            started_at: w.resets_at.map(|at| at.to_rfc3339()),
                            projected: None,
                            runs_out_at: None,
                            refused: false,
                        }
                    } else {
                        let started_at = kept
                            .started_at
                            .or_else(|| w.resets_at?.checked_sub_signed(window_length(&window)?));
                        let projection = match (w.utilization, started_at, w.resets_at) {
                            // A window the provider refuses has run out, whatever its utilization says.
                            _ if w.status == QuotaStatus::Rejected => None,
                            (Some(used), Some(start), Some(reset)) => {
                                project(used, start, reset, now)
                            }
                            _ => None,
                        };
                        QuotaWindow {
                            window,
                            utilization: w.utilization,
                            resets_at: w.resets_at.map(|at| at.to_rfc3339()),
                            status: w.status,
                            started_at: started_at.map(|at| at.to_rfc3339()),
                            projected: projection.map(|p| p.at_reset),
                            runs_out_at: projection
                                .and_then(|p| p.runs_out_at)
                                .map(|at| at.to_rfc3339()),
                            refused,
                        }
                    }
                })
                .collect(),
            observed_at: self.observed_at.to_rfc3339(),
            banked_resets: self.banked_resets.and_then(|Json(kept)| kept.at(now)),
        }
    }
}

const SELECT: &str = "select q.credential_id, c.kind, c.name, q.limited, q.resets_at, q.windows, q.observed_at, \
                      q.banked_resets from credential_quotas q join credentials c on c.id = q.credential_id";

/// The quotas of an owner's credentials that have had one reported, as they stand at `now`.
pub async fn list(db: &PgPool, owner: &str, now: DateTime<Utc>) -> sqlx::Result<Vec<Quota>> {
    let rows: Vec<QuotaRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} where c.owner = $1 order by c.kind, c.name"
    )))
    .bind(owner)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|row| row.into_quota(now)).collect())
}

/// What a limit's end is kept as among a credential's resets; the others are its windows.
pub const LIMIT: &str = "limit";

/// Keeps a credential's next resets as its quota, just stored, says (ADR 38): each window's, and its limit's end while
/// it's limited. A limit lifted before its end has no reset to announce.
async fn plan_resets(
    tx: &mut sqlx::PgConnection,
    credential: Uuid,
    state: &State,
) -> sqlx::Result<()> {
    let now = locked_now(&mut *tx).await?;
    for (window, kept) in &state.windows.0 {
        match kept.window.resets_at {
            Some(at) => keep_reset(&mut *tx, credential, window, at, now).await?,
            None => drop_pending_reset(&mut *tx, credential, window, now).await?,
        }
    }
    match limit_ends(state.limited, state.resets_at, state.observed_at) {
        Some(at) if state.limited => keep_reset(&mut *tx, credential, LIMIT, at, now).await?,
        _ => drop_pending_reset(&mut *tx, credential, LIMIT, now).await?,
    }
    Ok(())
}

/// The time once the quota row's lock is held, which a reset is still to come after or has passed by. The
/// transaction's `now()` won't do: a write that waited for the lock across a reset would take that reset as still to
/// come, and drop it before it's announced.
async fn locked_now(tx: &mut sqlx::PgConnection) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(tx)
        .await
}

/// Drops `what`'s reset still to come after `now`: the quota no longer says it has one.
async fn drop_pending_reset(
    tx: &mut sqlx::PgConnection,
    credential: Uuid,
    what: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "delete from quota_resets where credential_id = $1 and what = $2 and announced_at is null \
         and resets_at > $3",
    )
    .bind(credential)
    .bind(what)
    .bind(now)
    .execute(tx)
    .await?;
    Ok(())
}

/// Keeps `what`'s next reset at `at`, as a row of its own: resets that passed stay, announced or not, until they're
/// [`KEPT_FOR`] old ([`take_due_resets`]), while one still to come is replaced by `at`. An `at` within a minute of a
/// reset that passed is that reset, said a little differently (ChatGPT's say how long until it), and isn't announced
/// again; if it's still to come, it's kept unannounced, so the UIs are told of the quota once it has passed. Called
/// under the credential's quota row lock, so two reports of one reset can't both add it.
async fn keep_reset(
    tx: &mut sqlx::PgConnection,
    credential: Uuid,
    what: &str,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    drop_pending_reset(&mut *tx, credential, what, now).await?;
    sqlx::query(
        "with near as (
             select 1 from quota_resets where credential_id = $1 and what = $2
             and abs(extract(epoch from resets_at - $3)) <= 60
         )
         insert into quota_resets (credential_id, what, resets_at, announce)
         select $1, $2, $3, not exists (select 1 from near)
         where not exists (select 1 from near) or $3 > $4
         on conflict do nothing",
    )
    .bind(credential)
    .bind(what)
    .bind(at)
    .bind(now)
    .execute(tx)
    .await?;
    Ok(())
}

/// How long a reset is kept after it passes: announced once within [`ANNOUNCE_WITHIN`], and told to every replica's
/// UIs meanwhile.
const KEPT_FOR: Duration = Duration::days(2);

/// How long after it passes a reset is still announced; one older than that (a scan that stopped for longer, a reset
/// from before the upgrade) is left unannounced.
const ANNOUNCE_WITHIN: Duration = Duration::days(1);

/// A reset that passed, to announce, with whose account it is.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct DueReset {
    pub credential_id: Uuid,
    pub owner: String,
    pub kind: String,
    pub name: String,
    /// The window, or [`LIMIT`].
    pub what: String,
    pub resets_at: DateTime<Utc>,
}

/// Takes the resets that passed by `now` and weren't announced yet, up to [`ANNOUNCE_WITHIN`] back, for the caller to
/// announce. Each is taken once, by whichever replica asks first (ADR 38). Resets older than [`KEPT_FOR`] go.
pub async fn take_due_resets(db: &PgPool, now: DateTime<Utc>) -> sqlx::Result<Vec<DueReset>> {
    sqlx::query_as(
        "with due as (
             update quota_resets set announced_at = $1
             where announce and announced_at is null and resets_at <= $1 and resets_at > $1 - $2
             returning credential_id, what, resets_at
         ),
         old as (delete from quota_resets where resets_at < $1 - $3)
         select d.credential_id, c.owner, c.kind, c.name, d.what, d.resets_at
         from due d join credentials c on c.id = d.credential_id
         order by d.resets_at, d.credential_id, d.what",
    )
    .bind(now)
    .bind(ANNOUNCE_WITHIN)
    .bind(KEPT_FOR)
    .fetch_all(db)
    .await
}

/// When the next reset not yet announced is due, or the next whose quota the UIs are to be told of, if any.
pub async fn next_reset_due(
    db: &PgPool,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar(
        "select min(resets_at) from quota_resets where announced_at is null and resets_at > $1 - $2 \
         and (announce or resets_at > $1)",
    )
    .bind(now)
    .bind(ANNOUNCE_WITHIN)
    .fetch_one(db)
    .await
}

/// The resets after `since`, up to `now`, announced or not, as (owner, credential, when): whose quotas a replica tells
/// its own UIs changed.
pub async fn reset_between(
    db: &PgPool,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<(String, Uuid, DateTime<Utc>)>> {
    sqlx::query_as(
        "select distinct c.owner, r.credential_id, r.resets_at from quota_resets r join credentials c on c.id = r.credential_id
         where r.resets_at > $1 and r.resets_at <= $2",
    )
    .bind(since)
    .bind(now)
    .fetch_all(db)
    .await
}

/// Every quota that has been reported, with its credential's owner, as it stands at `now`.
pub async fn all(db: &PgPool, now: DateTime<Utc>) -> sqlx::Result<Vec<(String, Quota)>> {
    #[derive(sqlx::FromRow)]
    struct Owned {
        owner: String,
        #[sqlx(flatten)]
        row: QuotaRow,
    }
    let rows: Vec<Owned> = sqlx::query_as(sqlx::AssertSqlSafe(SELECT.replacen(
        "select ",
        "select c.owner, ",
        1,
    )))
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|o| (o.owner, o.row.into_quota(now)))
        .collect())
}

/// A credential's quota as it stands at `now`, if one was reported.
pub async fn for_credential(
    db: &PgPool,
    credential: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Quota>> {
    let row: Option<QuotaRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} where q.credential_id = $1"
    )))
    .bind(credential)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| row.into_quota(now)))
}

/// The resets of its limits a credential's quota keeps, as last read, and when that was.
pub async fn kept_banked(
    db: &PgPool,
    credential: Uuid,
) -> sqlx::Result<Option<(Banked, DateTime<Utc>)>> {
    let kept: Option<Option<Json<KeptBanked>>> =
        sqlx::query_scalar("select banked_resets from credential_quotas where credential_id = $1")
            .bind(credential)
            .fetch_optional(db)
            .await?;
    Ok(kept
        .flatten()
        .map(|Json(kept)| (kept.banked, kept.observed_at)))
}

/// Whether a credential is at its usage limit now, as far as its quota says.
pub async fn is_limited(db: &PgPool, credential: Uuid, now: DateTime<Utc>) -> sqlx::Result<bool> {
    Ok(for_credential(db, credential, now)
        .await?
        .is_some_and(|quota| quota.limited))
}

/// Whether a credential can't serve `model` now, as far as its quota says ([`limit_for`]).
pub async fn is_limited_for(
    db: &PgPool,
    credential: Uuid,
    model: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    Ok(for_credential(db, credential, now)
        .await?
        .is_some_and(|quota| limit_for(&quota, model).is_some()))
}

/// Until when a credential whose turn failed on its usage limit at `now` is kept as limited: the reset the failure
/// named, or [`PROBE_AFTER`] from now when it named none still to come.
pub fn limited_until(reset: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    reset
        .filter(|reset| *reset > now)
        .unwrap_or(now + PROBE_AFTER)
}

/// A turn failed on a credential's usage limit (#252): unless its quota already says it's limited, it's kept as
/// limited until [`limited_until`]; a reported limit with no reset takes the reset the failure names. That's not a
/// report of the quota: it doesn't move when the quota was last reported, so a report that came before the failure
/// but is stored after it still replaces it, with the reset it knows. Checked and written under the row's lock, like
/// reports. Says whether it changed.
pub async fn mark_limited(
    db: &PgPool,
    credential: Uuid,
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "insert into credential_quotas (credential_id, limited, windows, observed_at) \
         values ($1, false, '{}', to_timestamp(0)) on conflict (credential_id) do nothing",
    )
    .bind(credential)
    .execute(&mut *tx)
    .await?;
    let current: State = sqlx::query_as(
        "select limited, resets_at, windows, observed_at, banked_resets from credential_quotas where credential_id = $1 \
         for update",
    )
    .bind(credential)
    .fetch_one(&mut *tx)
    .await?;
    let names_reset = reset.is_some_and(|reset| reset > now);
    if current.limited_at(now) && (current.resets_at.is_some() || !names_reset) {
        return Ok(false);
    }
    let until = limited_until(reset, now);
    sqlx::query(
        "update credential_quotas set limited = true, resets_at = $2 where credential_id = $1",
    )
    .bind(credential)
    .bind(until)
    .execute(&mut *tx)
    .await?;
    let locked = locked_now(&mut tx).await?;
    keep_reset(&mut tx, credential, LIMIT, until, locked).await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::credentials::{CHATGPT, CLAUDE};

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn claude_reports_every_window_and_whether_it_is_refused() {
        let info = json!({
            "status": "rejected",
            "resetsAt": 1_793_190_000,
            "rateLimitType": "five_hour",
            "utilization": 1.0,
            "unifiedWindows": {
                "five_hour": {"utilization": 1.02, "resetsAt": 1_793_190_000, "status": "rejected", "surpassedThreshold": 1},
                "seven_day": {"utilization": 0.62, "resetsAt": 1_793_620_000, "status": "allowed_warning"},
            },
        });
        let observation = from_claude(&info, Utc::now()).unwrap();
        assert!(observation.limited);
        assert_eq!(
            observation.resets_at,
            DateTime::from_timestamp(1_793_190_000, 0)
        );
        assert_eq!(observation.windows.len(), 2);
        assert_eq!(
            observation.windows["five_hour"].status,
            QuotaStatus::Rejected
        );
        assert_eq!(
            observation.windows["seven_day"],
            Window {
                utilization: Some(0.62),
                resets_at: DateTime::from_timestamp(1_793_620_000, 0),
                status: QuotaStatus::Warning,
                refused: None,
            }
        );
    }

    #[test]
    fn a_spent_window_of_one_model_does_not_limit_the_account() {
        let fable = |status: &str, five_hour: &str, overage: &str| {
            json!({
                "status": status,
                "resetsAt": 1_793_620_000,
                "rateLimitType": "seven_day_overage_included",
                "utilization": 1.0,
                "unifiedWindows": {
                    "five_hour": {"utilization": 0.3, "resetsAt": 1_793_190_000, "status": five_hour},
                    "seven_day": {"utilization": 0.7, "resetsAt": 1_793_620_000, "status": "allowed"},
                    "seven_day_overage_included": {"utilization": 1.0, "resetsAt": 1_793_620_000, "status": "rejected"},
                    "overage": {"utilization": 1.0, "status": overage},
                },
            })
        };
        // Fable's allowance and the usage credits spent, the shared windows not: only Fable is refused.
        let observation =
            from_claude(&fable("rejected", "allowed", "rejected"), Utc::now()).unwrap();
        assert!(!observation.limited);
        assert_eq!(observation.resets_at, None);
        let spent = &observation.windows["seven_day_overage_included"];
        assert_eq!(spent.status, QuotaStatus::Rejected);
        assert_eq!(spent.refused, Some(true));
        // Usage credits left: Fable runs on them, so it isn't refused, though its window shows spent.
        let observation = from_claude(&fable("allowed", "allowed", "allowed"), Utc::now()).unwrap();
        assert!(!observation.limited);
        let spent = &observation.windows["seven_day_overage_included"];
        assert_eq!(spent.status, QuotaStatus::Rejected);
        assert_eq!(spent.refused, Some(false));
        // A shared window spent too: the account is limited until that one resets.
        let observation =
            from_claude(&fable("rejected", "rejected", "rejected"), Utc::now()).unwrap();
        assert!(observation.limited);
        assert_eq!(
            observation.resets_at,
            DateTime::from_timestamp(1_793_190_000, 0)
        );
        // A report of the refusal alone, without utilization, still keeps it and its reset.
        let bare = json!({"status": "rejected", "resetsAt": 1_793_620_000, "rateLimitType": "seven_day_overage_included"});
        let observation = from_claude(&bare, Utc::now()).unwrap();
        assert!(!observation.limited);
        let spent = &observation.windows["seven_day_overage_included"];
        assert_eq!(spent.refused, Some(true));
        assert_eq!(spent.utilization, None);
        assert_eq!(spent.resets_at, DateTime::from_timestamp(1_793_620_000, 0));
    }

    #[test]
    fn a_model_is_refused_by_its_own_window_and_the_default_by_any() {
        let window = |name: &str, refused| QuotaWindow {
            window: name.into(),
            utilization: Some(1.0),
            resets_at: Some("2026-12-30T10:00:00Z".into()),
            status: QuotaStatus::Rejected,
            started_at: None,
            projected: None,
            runs_out_at: None,
            refused,
        };
        let mut quota = Quota {
            credential_id: Uuid::nil(),
            kind: CLAUDE.into(),
            name: "work".into(),
            limited: false,
            resets_at: None,
            windows: vec![
                window("overage", false),
                window("seven_day_overage_included", true),
            ],
            observed_at: "2026-12-23T10:00:00Z".into(),
            banked_resets: None,
        };
        let fable_reset = Some(Limit {
            resets_at: Some(at("2026-12-30T10:00:00Z")),
        });
        assert_eq!(limit_for(&quota, Some("claude-fable-5-2")), fable_reset);
        assert_eq!(limit_for(&quota, Some("fable")), fable_reset);
        assert_eq!(limit_for(&quota, None), fable_reset);
        assert_eq!(limit_for(&quota, Some("sonnet")), None);
        assert_eq!(limit_for(&quota, Some("claude-opus-5-5")), None);
        quota.windows[1].refused = false;
        assert_eq!(limit_for(&quota, None), None);
        quota.limited = true;
        quota.resets_at = Some("2026-12-23T15:00:00Z".into());
        assert_eq!(
            limit_for(&quota, Some("sonnet")),
            Some(Limit {
                resets_at: Some(at("2026-12-23T15:00:00Z"))
            })
        );
    }

    #[test]
    fn an_older_claude_reports_only_the_limiting_window() {
        let info = json!({"status": "allowed", "resetsAt": 1_793_190_000, "rateLimitType": "seven_day", "utilization": 0.4});
        let observation = from_claude(&info, Utc::now()).unwrap();
        assert!(!observation.limited);
        assert_eq!(observation.resets_at, None);
        assert_eq!(
            observation.windows.keys().collect::<Vec<_>>(),
            ["seven_day"]
        );
        assert_eq!(observation.windows["seven_day"].utilization, Some(0.4));
        // A status alone says nothing of any window.
        let observation = from_claude(&json!({"status": "allowed"}), Utc::now()).unwrap();
        assert!(observation.windows.is_empty());
        assert_eq!(from_claude(&Value::Null, Utc::now()), None);
    }

    #[test]
    fn chatgpt_reports_its_windows_by_length() {
        let now = at("2026-10-28T12:00:00Z");
        let usage = json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": false,
                "limit_reached": true,
                "primary_window": {"used_percent": 100.0, "limit_window_seconds": 18_000, "reset_after_seconds": 3_600},
                "secondary_window": {"used_percent": 41.5, "limit_window_seconds": 604_800, "reset_at": 1_793_620_000},
            },
        });
        let observation = from_codex(&usage, now).unwrap().unwrap();
        assert!(observation.limited);
        assert_eq!(observation.resets_at, Some(at("2026-10-28T13:00:00Z")));
        assert_eq!(
            observation.windows["five_hour"].status,
            QuotaStatus::Rejected
        );
        assert_eq!(
            observation.windows["seven_day"],
            Window {
                utilization: Some(0.415),
                resets_at: DateTime::from_timestamp(1_793_620_000, 0),
                status: QuotaStatus::Allowed,
                refused: None,
            }
        );
        assert_eq!(window_name(7_200), "2_hour");
        assert_eq!(
            from_codex(&json!({"plan_type": "free", "rate_limit": null}), now),
            Ok(None)
        );
    }

    #[test]
    fn a_chatgpt_report_it_doesnt_recognise_is_an_error() {
        let now = at("2026-10-28T12:00:00Z");
        let window = json!({"used_percent": 10.0, "limit_window_seconds": 18_000, "reset_after_seconds": 60});
        for report in [
            json!({}),
            json!({"rate_limit": "none"}),
            json!({"rate_limit": {}}),
            json!({"rate_limit": {"allowed": true}}),
            json!({"rate_limit": {"allowed": true, "limit_reached": false, "primary_window": {"used_percent": 10.0}}}),
            json!({"rate_limit": {"allowed": true, "limit_reached": false, "primary_window": {"usedPercent": 10.0, "limit_window_seconds": 18_000}}}),
            json!({"rate_limit": {"allowed": true, "limit_reached": false, "primary_window": {"used_percent": 10.0, "limit_window_seconds": 18_000}}}),
        ] {
            assert!(from_codex(&report, now).is_err(), "{report}");
        }
        let fine = json!({"rate_limit": {"allowed": true, "limit_reached": false, "primary_window": window, "secondary_window": null}});
        assert_eq!(
            from_codex(&fine, now)
                .unwrap()
                .unwrap()
                .windows
                .keys()
                .collect::<Vec<_>>(),
            ["five_hour"]
        );
    }

    fn observation(at_: &str, limited: bool, windows: &[(&str, f64)]) -> Observation {
        Observation {
            banked: None,
            observed_at: at(at_),
            limited,
            resets_at: None,
            windows: windows
                .iter()
                .map(|(name, utilization)| {
                    (
                        (*name).to_owned(),
                        Window {
                            utilization: Some(*utilization),
                            resets_at: None,
                            status: status_of(Some(*utilization)),
                            refused: None,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn an_older_report_never_replaces_a_newer_one() {
        let empty = State {
            banked_resets: None,
            limited: false,
            resets_at: None,
            windows: Json(BTreeMap::new()),
            observed_at: at("1970-01-01T00:00:00Z"),
        };
        let newer = observation("2026-10-28T12:01:00Z", true, &[("five_hour", 1.0)]);
        let older = observation(
            "2026-10-28T12:00:00Z",
            false,
            &[("five_hour", 0.9), ("seven_day", 0.5)],
        );
        // The older one arrives last: the newer refusal and window stand, and only the window it alone has is taken.
        let state = merge(merge(empty, &newer).0, &older).0;
        assert!(state.limited);
        assert_eq!(state.observed_at, newer.observed_at);
        assert_eq!(state.windows["five_hour"].window.utilization, Some(1.0));
        assert_eq!(state.windows["seven_day"].window.utilization, Some(0.5));
        assert_eq!(state.windows["seven_day"].observed_at, older.observed_at);
    }

    #[test]
    fn a_refusal_stands_until_a_report_of_its_model_lifts_it() {
        let empty = State {
            banked_resets: None,
            limited: false,
            resets_at: None,
            windows: Json(BTreeMap::new()),
            observed_at: at("1970-01-01T00:00:00Z"),
        };
        let report = |status: &str, limiting: &str, minute: u32| {
            let info = json!({
                "status": status,
                "resetsAt": 1_793_620_000,
                "rateLimitType": limiting,
                "unifiedWindows": {
                    "seven_day": {"utilization": 0.7, "resetsAt": 1_793_620_000, "status": "allowed"},
                    "seven_day_overage_included": {"utilization": 1.0, "resetsAt": 1_793_620_000, "status": "rejected"},
                },
            });
            from_claude(&info, at(&format!("2026-12-23T12:{minute:02}:00Z"))).unwrap()
        };
        let refused = |state: &State| state.windows["seven_day_overage_included"].window.refused;
        let state = merge(empty, &report("rejected", "seven_day_overage_included", 0)).0;
        assert_eq!(refused(&state), Some(true));
        // A Sonnet request's report lists Fable's window spent, but says nothing of whether Fable runs.
        let state = merge(state, &report("allowed", "seven_day", 1)).0;
        assert_eq!(refused(&state), Some(true));
        // A Fable request let through, on usage credits: it runs.
        let state = merge(state, &report("allowed", "seven_day_overage_included", 2)).0;
        assert_eq!(refused(&state), Some(false));
        // Stored in either order, the Sonnet report's newer utilization and the Fable refusal both stand.
        let (fable, sonnet) = (
            report("rejected", "seven_day_overage_included", 3),
            report("allowed", "seven_day", 4),
        );
        for (first, second) in [(&fable, &sonnet), (&sonnet, &fable)] {
            let state = merge(merge(state.clone(), first).0, second).0;
            assert_eq!(refused(&state), Some(true));
            let kept = &state.windows["seven_day_overage_included"];
            assert_eq!(kept.observed_at, sonnet.observed_at);
            assert_eq!(kept.refused_at, Some(fable.observed_at));
        }
    }

    #[test]
    fn a_quota_reads_as_of_now() {
        let row = || QuotaRow {
            banked_resets: None,
            credential_id: Uuid::nil(),
            kind: CLAUDE.into(),
            name: "work".into(),
            limited: true,
            resets_at: Some(at("2026-10-28T13:00:00Z")),
            windows: Json(BTreeMap::from([
                (
                    "five_hour".into(),
                    Kept {
                        window: Window {
                            utilization: Some(1.0),
                            resets_at: Some(at("2026-10-28T13:00:00Z")),
                            status: QuotaStatus::Rejected,
                            refused: None,
                        },
                        observed_at: at("2026-10-28T12:00:00Z"),
                        started_at: None,
                        refused_at: None,
                    },
                ),
                (
                    "seven_day".into(),
                    Kept {
                        window: Window {
                            utilization: Some(0.7),
                            resets_at: Some(at("2026-11-01T00:00:00Z")),
                            status: QuotaStatus::Allowed,
                            refused: None,
                        },
                        observed_at: at("2026-10-28T12:00:00Z"),
                        started_at: None,
                        refused_at: None,
                    },
                ),
            ])),
            observed_at: at("2026-10-28T12:00:00Z"),
        };
        let before = row().into_quota(at("2026-10-28T12:30:00Z"));
        assert!(before.limited);
        assert_eq!(before.windows[0].utilization, Some(1.0));

        let after = row().into_quota(at("2026-10-28T13:00:00Z"));
        assert!(!after.limited);
        assert_eq!(after.resets_at, None);
        assert_eq!(
            after.windows[0],
            QuotaWindow {
                window: "five_hour".into(),
                utilization: Some(0.0),
                resets_at: None,
                status: QuotaStatus::Allowed,
                started_at: Some("2026-10-28T13:00:00+00:00".into()),
                projected: None,
                runs_out_at: None,
                refused: false,
            }
        );
        assert_eq!(after.windows[1].utilization, Some(0.7));
    }

    fn report(observed_at: DateTime<Utc>, window_resets: DateTime<Utc>) -> Observation {
        Observation {
            banked: None,
            observed_at,
            limited: false,
            resets_at: None,
            windows: [(
                "five_hour".to_owned(),
                Window {
                    utilization: Some(0.5),
                    resets_at: Some(window_resets),
                    status: QuotaStatus::Allowed,
                    refused: None,
                },
            )]
            .into(),
        }
    }

    fn whats(due: &[DueReset]) -> Vec<(&str, DateTime<Utc>)> {
        due.iter().map(|d| (d.what.as_str(), d.resets_at)).collect()
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_is_taken_once_after_it_passes(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let at = now + Duration::minutes(10);
        store(&db, credential, &report(now, at)).await.unwrap();
        assert_eq!(next_reset_due(&db, now).await.unwrap(), Some(at));
        assert!(
            take_due_resets(&db, now).await.unwrap().is_empty(),
            "not yet"
        );
        // A replica that only starts two hours after it still finds it.
        let later = at + Duration::hours(2);
        let due = take_due_resets(&db, later).await.unwrap();
        assert_eq!(whats(&due), [("five_hour", at)]);
        assert_eq!(
            (due[0].owner.as_str(), due[0].credential_id),
            ("dev", credential)
        );
        assert!(
            take_due_resets(&db, later).await.unwrap().is_empty(),
            "another replica takes nothing"
        );
        assert_eq!(
            reset_between(&db, now, later).await.unwrap(),
            [("dev".to_owned(), credential, at)]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_is_kept_when_the_next_period_is_stored_before_it_is_announced(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let passed = now - Duration::minutes(1);
        store(&db, credential, &report(now - Duration::hours(2), passed))
            .await
            .unwrap();
        // The poll that stored it reports the next period before anyone looked, and then nothing more.
        let next = now + Duration::hours(5);
        store(&db, credential, &report(now, next)).await.unwrap();
        assert_eq!(
            whats(&take_due_resets(&db, now).await.unwrap()),
            [("five_hour", passed)]
        );
        // A replica that looks after the next period was stored still tells its UIs of the reset.
        assert_eq!(
            reset_between(&db, passed - Duration::seconds(1), now)
                .await
                .unwrap(),
            [("dev".to_owned(), credential, passed)]
        );
        assert_eq!(next_reset_due(&db, now).await.unwrap(), Some(next));
        assert_eq!(
            whats(
                &take_due_resets(&db, next + Duration::minutes(1))
                    .await
                    .unwrap()
            ),
            [("five_hour", next)]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_left_unannounced_for_too_long_doesnt_hold_back_the_next(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        // From before the upgrade, or a scan that stopped for more than a day.
        let old = now - Duration::hours(30);
        sqlx::query("insert into quota_resets (credential_id, what, resets_at) values ($1, 'five_hour', $2)")
            .bind(credential)
            .bind(old)
            .execute(&db)
            .await
            .unwrap();
        let at = now + Duration::minutes(10);
        store(&db, credential, &report(now, at)).await.unwrap();
        assert_eq!(next_reset_due(&db, now).await.unwrap(), Some(at));
        assert_eq!(
            whats(
                &take_due_resets(&db, at + Duration::minutes(1))
                    .await
                    .unwrap()
            ),
            [("five_hour", at)]
        );
        // Gone once it's past keeping.
        take_due_resets(&db, old + KEPT_FOR + Duration::seconds(1))
            .await
            .unwrap();
        let left: i64 =
            sqlx::query_scalar("select count(*) from quota_resets where resets_at = $1")
                .bind(old)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(left, 0);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_said_a_little_differently_is_announced_once(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let at = now + Duration::minutes(10);
        store(&db, credential, &report(now, at)).await.unwrap();
        store(
            &db,
            credential,
            &report(now + Duration::seconds(5), at + Duration::seconds(3)),
        )
        .await
        .unwrap();
        let later = at + Duration::minutes(1);
        // Kept at the time the quota now says, so it's announced once that has passed.
        assert_eq!(
            next_reset_due(&db, now).await.unwrap(),
            Some(at + Duration::seconds(3))
        );
        assert_eq!(
            whats(&take_due_resets(&db, later).await.unwrap()),
            [("five_hour", at + Duration::seconds(3))]
        );
        // And once more after it passed, by a report a little behind.
        store(&db, credential, &report(later, at + Duration::seconds(20)))
            .await
            .unwrap();
        assert!(take_due_resets(&db, later).await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_moved_a_little_later_after_it_passed_is_told_again_but_not_announced(
        db: PgPool,
    ) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let passed = now - Duration::seconds(10);
        store(&db, credential, &report(now - Duration::hours(1), passed))
            .await
            .unwrap();
        assert_eq!(
            whats(&take_due_resets(&db, now).await.unwrap()),
            [("five_hour", passed)]
        );
        // Stored after the old time and before the new one.
        let moved = now + Duration::seconds(20);
        store(&db, credential, &report(now, moved)).await.unwrap();
        assert_eq!(next_reset_due(&db, now).await.unwrap(), Some(moved));
        let after = moved + Duration::seconds(1);
        assert!(take_due_resets(&db, after).await.unwrap().is_empty());
        assert_eq!(
            reset_between(&db, now, after).await.unwrap(),
            [("dev".to_owned(), credential, moved)]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_that_passes_while_a_report_waits_for_the_lock_is_kept(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let at = now + Duration::seconds(2);
        store(&db, credential, &report(now, at)).await.unwrap();
        let mut held = db.begin().await.unwrap();
        sqlx::query("select 1 from credential_quotas where credential_id = $1 for update")
            .bind(credential)
            .execute(&mut *held)
            .await
            .unwrap();
        // A report of the next period, sent before the reset, that waits for the lock until after it.
        let next = now + Duration::hours(5);
        let waiting = tokio::spawn({
            let db = db.clone();
            async move {
                store(&db, credential, &report(now + Duration::seconds(1), next))
                    .await
                    .unwrap()
            }
        });
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        held.commit().await.unwrap();
        waiting.await.unwrap();
        assert_eq!(
            whats(&take_due_resets(&db, Utc::now()).await.unwrap()),
            [("five_hour", at)]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_reset_from_before_the_upgrade_that_a_later_report_keeps_isnt_announced(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let passed = now - Duration::hours(1);
        let mut before = report(now - Duration::hours(2), now + Duration::hours(3));
        before.windows.insert(
            "seven_day".to_owned(),
            Window {
                utilization: Some(0.2),
                resets_at: Some(passed),
                status: QuotaStatus::Allowed,
                refused: None,
            },
        );
        store(&db, credential, &before).await.unwrap();
        // As the upgrade keeps a reset that passed before it.
        sqlx::query("update quota_resets set announce = false where what = 'seven_day'")
            .execute(&db)
            .await
            .unwrap();
        // The first report after: the seven-day window isn't in it, so it's kept as it was.
        store(&db, credential, &report(now, now + Duration::hours(3)))
            .await
            .unwrap();
        assert!(take_due_resets(&db, now).await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_window_whose_reset_a_newer_report_clears_has_none_to_announce(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let at = now + Duration::minutes(10);
        store(&db, credential, &report(now, at)).await.unwrap();
        let mut cleared = report(now + Duration::seconds(1), at);
        cleared.windows.get_mut("five_hour").unwrap().resets_at = None;
        store(&db, credential, &cleared).await.unwrap();
        assert_eq!(next_reset_due(&db, now).await.unwrap(), None);
        assert!(
            take_due_resets(&db, at + Duration::minutes(1))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_limit_lifted_before_its_end_has_no_reset_to_announce(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        assert!(mark_limited(&db, credential, None, now).await.unwrap());
        let ends = now + PROBE_AFTER;
        assert_eq!(next_reset_due(&db, now).await.unwrap(), Some(ends));
        let mut lifted = report(now + Duration::seconds(1), now + Duration::hours(5));
        lifted.windows.clear();
        store(&db, credential, &lifted).await.unwrap();
        assert!(
            take_due_resets(&db, ends + Duration::minutes(1))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_failed_turn_that_names_its_reset_is_limited_until_then(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let reset = now + Duration::hours(3);
        assert!(
            mark_limited(&db, credential, Some(reset), now)
                .await
                .unwrap()
        );
        assert_eq!(next_reset_due(&db, now).await.unwrap(), Some(reset));
        let quota = for_credential(&db, credential, now).await.unwrap().unwrap();
        assert!(quota.limited);
        assert_eq!(
            quota.resets_at.as_deref().and_then(|r| r.parse().ok()),
            Some(reset)
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_failed_turn_names_the_reset_a_limited_report_without_one_left_out(db: PgPool) {
        let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let mut limited = report(now, now + Duration::hours(5));
        limited.limited = true;
        limited.windows.clear();
        store(&db, credential, &limited).await.unwrap();
        let reset = now + Duration::minutes(5);
        assert!(
            mark_limited(&db, credential, Some(reset), now)
                .await
                .unwrap()
        );
        let quota = for_credential(&db, credential, now).await.unwrap().unwrap();
        assert_eq!(
            quota.resets_at.as_deref().and_then(|r| r.parse().ok()),
            Some(reset)
        );
        assert!(!mark_limited(&db, credential, None, now).await.unwrap());
        let known = now + Duration::hours(2);
        assert!(
            !mark_limited(&db, credential, Some(known), now)
                .await
                .unwrap()
        );
    }
    #[test]
    fn a_failed_turn_without_a_reset_to_come_is_limited_for_a_while() {
        let now = Utc::now();
        assert_eq!(limited_until(None, now), now + PROBE_AFTER);
        assert_eq!(
            limited_until(Some(now - Duration::minutes(1)), now),
            now + PROBE_AFTER
        );
        let reset = now + Duration::hours(3);
        assert_eq!(limited_until(Some(reset), now), reset);
    }
    fn weekly(at_: &str, utilization: f64, resets: &str) -> Observation {
        Observation {
            banked: None,
            observed_at: at(at_),
            limited: false,
            resets_at: None,
            windows: [(
                "seven_day".to_owned(),
                Window {
                    utilization: Some(utilization),
                    resets_at: Some(at(resets)),
                    status: QuotaStatus::Allowed,
                    refused: None,
                },
            )]
            .into(),
        }
    }

    fn empty() -> State {
        State {
            limited: false,
            resets_at: None,
            windows: Json(BTreeMap::new()),
            observed_at: DateTime::UNIX_EPOCH,
            banked_resets: None,
        }
    }

    fn started_at(state: &State) -> Option<DateTime<Utc>> {
        state.windows["seven_day"].started_at
    }

    #[test]
    fn a_window_whose_use_falls_before_its_reset_started_over_then() {
        let reset = "2026-12-15T06:00:00Z";
        let (state, early) = merge(empty(), &weekly("2026-12-10T13:00:00Z", 0.99, reset));
        assert!(early.is_empty());
        assert_eq!(started_at(&state), None);

        // Claude's on 2026-12-10: from 99% to nothing, its reset where it was.
        let (state, early) = merge(state, &weekly("2026-12-10T14:00:00Z", 0.0, reset));
        assert_eq!(early, ["seven_day"]);
        assert_eq!(started_at(&state), Some(at("2026-12-10T14:00:00Z")));

        // Kept while the reset stays, and use rises again.
        let (state, early) = merge(state, &weekly("2026-12-11T14:00:00Z", 0.2, reset));
        assert!(early.is_empty());
        assert_eq!(started_at(&state), Some(at("2026-12-10T14:00:00Z")));
        let quota = QuotaRow {
            banked_resets: None,
            credential_id: Uuid::nil(),
            kind: CLAUDE.into(),
            name: "work".into(),
            limited: false,
            resets_at: None,
            windows: state.windows,
            observed_at: state.observed_at,
        }
        .into_quota(at("2026-12-12T14:00:00Z"));
        let window = &quota.windows[0];
        assert_eq!(
            window.started_at.as_deref(),
            Some("2026-12-10T14:00:00+00:00")
        );
        // 20% in two days of the four and two thirds to its reset.
        let projected = window.projected.unwrap();
        assert!((projected - 0.2 * 112.0 / 48.0).abs() < 1e-9, "{projected}");
        assert_eq!(window.runs_out_at, None);
    }

    #[test]
    fn a_window_that_resets_as_it_said_or_moves_its_reset_unused_did_not_start_over_early() {
        let (state, _) = merge(
            empty(),
            &weekly("2026-12-14T12:00:00Z", 0.9, "2026-12-15T06:00:00Z"),
        );
        // Its reset passed: announced by the reset, and starts at it.
        let (passed, early) = merge(
            state,
            &weekly("2026-12-15T07:00:00Z", 0.01, "2026-12-22T06:00:00Z"),
        );
        assert!(early.is_empty());
        assert_eq!(started_at(&passed), None);

        // ChatGPT's moves its reset while idle, its use with it.
        let (moved, early) = merge(
            passed,
            &weekly("2026-12-16T07:00:00Z", 0.01, "2026-12-22T10:30:00Z"),
        );
        assert!(early.is_empty());
        assert_eq!(started_at(&moved), None);
    }

    #[test]
    fn a_window_that_starts_over_with_a_new_reset_started_its_length_before_it() {
        let (state, _) = merge(
            empty(),
            &weekly("2026-12-10T18:00:00Z", 0.98, "2026-12-14T20:00:00Z"),
        );
        let (state, early) = merge(
            state,
            &weekly("2026-12-10T19:05:00Z", 0.0, "2026-12-17T19:00:00Z"),
        );
        assert_eq!(early, ["seven_day"]);
        assert_eq!(started_at(&state), Some(at("2026-12-10T19:00:00Z")));
        // Never after the report that showed it.
        let (state, _) = merge(
            state,
            &weekly("2026-12-11T10:00:00Z", 0.3, "2026-12-17T19:00:00Z"),
        );
        let (state, _) = merge(
            state,
            &weekly("2026-12-11T10:05:00Z", 0.0, "2026-12-18T12:00:00Z"),
        );
        assert_eq!(started_at(&state), Some(at("2026-12-11T10:05:00Z")));
    }

    #[test]
    fn a_projection_draws_a_straight_line_from_the_start() {
        let start = at("2026-12-08T06:00:00Z");
        let reset = start + Duration::days(7);
        // Too early to say.
        assert_eq!(project(0.1, start, reset, start + Duration::hours(5)), None);
        let on_course = project(0.2, start, reset, start + Duration::days(2)).unwrap();
        assert!((on_course.at_reset - 0.7).abs() < 1e-9);
        assert_eq!(on_course.runs_out_at, None);
        let running_out = project(0.5, start, reset, start + Duration::days(2)).unwrap();
        assert!((running_out.at_reset - 1.75).abs() < 1e-9);
        assert_eq!(running_out.runs_out_at, Some(start + Duration::days(4)));
        // Run out already, or past its reset: nothing to project.
        assert_eq!(project(1.0, start, reset, start + Duration::days(2)), None);
        assert_eq!(project(0.5, start, reset, reset), None);
    }

    #[test]
    fn a_fall_of_half_a_percent_starts_a_window_over_and_less_does_not() {
        let reset = "2026-12-15T06:00:00Z";
        let (state, _) = merge(empty(), &weekly("2026-12-10T13:00:00Z", 0.075, reset));
        let (state, early) = merge(state, &weekly("2026-12-10T14:00:00Z", 0.071, reset));
        assert!(early.is_empty());
        let (_, early) = merge(state, &weekly("2026-12-10T15:00:00Z", 0.067, reset));
        assert!(early.is_empty(), "from 7.1%");
        let (state, _) = merge(empty(), &weekly("2026-12-10T13:00:00Z", 0.075, reset));
        let (_, early) = merge(state, &weekly("2026-12-10T14:00:00Z", 0.07, reset));
        assert_eq!(early, ["seven_day"]);
    }

    #[test]
    fn a_window_the_provider_refuses_has_no_projection() {
        let mut report = weekly("2026-12-11T06:00:00Z", 0.99, "2026-12-15T06:00:00Z");
        report.windows.get_mut("seven_day").unwrap().status = QuotaStatus::Rejected;
        let (state, _) = merge(empty(), &report);
        let quota = QuotaRow {
            banked_resets: None,
            credential_id: Uuid::nil(),
            kind: CLAUDE.into(),
            name: "work".into(),
            limited: true,
            resets_at: None,
            windows: state.windows,
            observed_at: state.observed_at,
        }
        .into_quota(at("2026-12-11T07:00:00Z"));
        assert_eq!(quota.windows[0].projected, None);
        assert_eq!(quota.windows[0].runs_out_at, None);
    }

    #[test]
    fn a_window_length_out_of_range_is_unknown() {
        assert_eq!(window_length("99999999999999999_day"), None);
    }

    #[test]
    fn a_window_s_length_is_told_by_its_name() {
        assert_eq!(window_length("five_hour"), Some(Duration::hours(5)));
        assert_eq!(window_length("seven_day_opus"), Some(Duration::days(7)));
        assert_eq!(window_length("1_day"), Some(Duration::days(1)));
        assert_eq!(window_length("90_minute"), Some(Duration::minutes(90)));
        assert_eq!(window_length("monthly"), None);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn keeping_a_report_says_which_windows_started_over_early(db: PgPool) {
        let credential = sloppod_db::test_util::credential(&db, "dev", CLAUDE).await;
        let reset = "2030-01-08T06:00:00Z";
        let first = store_under(
            &db,
            None,
            credential,
            &weekly("2030-01-03T13:00:00Z", 0.99, reset),
        )
        .await
        .unwrap();
        assert!(first.started_over.is_empty());
        let fell = store_under(
            &db,
            None,
            credential,
            &weekly("2030-01-03T14:00:00Z", 0.0, reset),
        )
        .await
        .unwrap();
        assert_eq!(fell.started_over, ["seven_day"]);
        let quota = for_credential(&db, credential, at("2030-01-04T14:00:00Z"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            quota.windows[0].started_at.as_deref(),
            Some("2030-01-03T14:00:00+00:00")
        );
    }

    fn usage(resets: Value) -> Value {
        let mut usage = json!({
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {"used_percent": 10.0, "limit_window_seconds": 18_000, "reset_after_seconds": 60},
            },
        });
        if !resets.is_null() {
            usage["rate_limit_reset_credits"] = resets;
        }
        usage
    }

    #[test]
    fn chatgpt_counts_the_resets_a_login_holds_and_none_it_cant_read() {
        let now = at("2026-12-22T12:00:00Z");
        let counted = |resets: Value| {
            let observation = from_codex(&usage(resets), now).unwrap().unwrap();
            assert_eq!(observation.windows.len(), 1, "the limits stand either way");
            observation.banked.unwrap().count
        };
        assert_eq!(counted(json!({"available_count": 2})), 2);
        assert_eq!(counted(Value::Null), 0);
        assert_eq!(counted(json!({"available_count": -1})), 0);
        assert_eq!(counted(json!({"available_count": "2"})), 0);
        assert_eq!(counted(json!([2])), 0);
        assert_eq!(counted(json!({})), 0);
    }

    #[test]
    fn chatgpt_lists_the_resets_it_can_use() {
        let windows = ["five_hour".to_owned(), "seven_day".to_owned()];
        let list = json!({
            "credits": [
                {"id": "credit-1", "reset_type": "codex_rate_limits", "status": "available",
                 "granted_at": "2026-06-17T00:00:00Z", "expires_at": "2026-07-17T00:00:00Z",
                 "title": "Full reset (Weekly + 5 hr)", "description": "Ready to redeem"},
                {"id": "credit-2", "reset_type": "something_new", "status": "available",
                 "granted_at": "2026-06-18T00:00:00Z", "expires_at": null},
                {"id": "credit-3", "reset_type": "codex_rate_limits", "status": "redeemed",
                 "granted_at": "2026-06-18T00:00:00Z"},
            ],
            "available_count": 2,
        });
        let resets = from_codex_resets(&list, &windows).unwrap();
        assert_eq!(
            resets,
            [
                BankedReset {
                    id: "credit-1".into(),
                    kind: "codex_rate_limits".into(),
                    label: Some("Full reset (Weekly + 5 hr)".into()),
                    count: 1,
                    expires_at: Some(at("2026-07-17T00:00:00Z")),
                    clears: Some(windows.to_vec()),
                    usable_now: None,
                    use_requires_limit: None,
                },
                BankedReset {
                    id: "credit-2".into(),
                    kind: "something_new".into(),
                    label: None,
                    count: 1,
                    expires_at: None,
                    clears: None,
                    usable_now: None,
                    use_requires_limit: None,
                },
            ]
        );
        for list in [
            json!({}),
            json!({"credits": {}}),
            json!({"credits": [{"id": "c", "status": "available"}]}),
            json!({"credits": [{"id": "c", "reset_type": "x", "status": "available", "expires_at": "soon"}]}),
            json!({"credits": [{"id": "c", "reset_type": "x", "status": "available", "expires_at": 5}]}),
        ] {
            assert!(from_codex_resets(&list, &windows).is_err(), "{list}");
        }
    }

    fn reset(id: &str, expires_at: Option<&str>) -> BankedReset {
        BankedReset {
            id: id.into(),
            kind: "codex_rate_limits".into(),
            label: None,
            count: 1,
            expires_at: expires_at.map(at),
            clears: None,
            usable_now: None,
            use_requires_limit: None,
        }
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn banked_resets_are_kept_until_a_report_says_otherwise_and_drop_as_they_expire(
        db: PgPool,
    ) {
        let credential = sloppod_db::test_util::credential(&db, "dev", CHATGPT).await;
        let reset_ = "2030-01-08T06:00:00Z";
        let mut report = weekly("2030-01-03T13:00:00Z", 0.5, reset_);
        report.banked = Some(Banked {
            count: 3,
            resets: vec![
                reset("a", Some("2030-01-10T00:00:00Z")),
                reset("b", Some("2030-01-05T00:00:00Z")),
                reset("c", None),
            ],
        });
        store(&db, credential, &report).await.unwrap();
        // A report that doesn't say keeps them.
        store(
            &db,
            credential,
            &weekly("2030-01-03T14:00:00Z", 0.6, reset_),
        )
        .await
        .unwrap();
        let banked = |now: &str| {
            let db = db.clone();
            let now = at(now);
            async move {
                for_credential(&db, credential, now)
                    .await
                    .unwrap()
                    .unwrap()
                    .banked_resets
            }
        };
        let held = banked("2030-01-04T00:00:00Z").await.unwrap();
        assert_eq!(held.count, 3);
        assert_eq!(held.observed_at, "2030-01-03T13:00:00+00:00");
        let after_one = banked("2030-01-06T00:00:00Z").await.unwrap();
        assert_eq!(after_one.count, 2);
        assert_eq!(
            after_one
                .resets
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "c"]
        );
        let (kept, at_) = kept_banked(&db, credential).await.unwrap().unwrap();
        assert_eq!((kept.count, at_), (3, at("2030-01-03T13:00:00Z")));
        // An older report changes nothing; a newer one that holds none clears them.
        let mut older = weekly("2030-01-03T12:00:00Z", 0.4, reset_);
        older.banked = Some(Banked::default());
        store(&db, credential, &older).await.unwrap();
        assert_eq!(banked("2030-01-04T00:00:00Z").await.unwrap().count, 3);
        let mut none = weekly("2030-01-03T15:00:00Z", 0.7, reset_);
        none.banked = Some(Banked::default());
        store(&db, credential, &none).await.unwrap();
        assert_eq!(banked("2030-01-04T00:00:00Z").await, None);
    }
}
