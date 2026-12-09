//! What's left of each inference credential's usage limits (#140). Claude Code reports a Claude subscription's in its
//! sessions' `usage_update`s; a ChatGPT login's are read from ChatGPT, since codex-acp doesn't report them. Reading
//! and keeping the reports is `sloppod_accounts::quota`'s, re-exported here.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sloppod_protocol::api::Quota;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::credentials::{CHATGPT, CLAUDE, CredentialRow};
use crate::events::{self, Event};
use crate::{AppState, db};

pub use sloppod_accounts::quota::*;
pub use sloppod_state::quota::{Change, Quotas};

/// Where the Codex CLI reads a ChatGPT login's limits.
const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Sends an owner's UI connection each change of `owner`'s quotas, as a `_sloppod/quota` notification:
/// `{credentialId, quota}`, `quota` null once the credential is gone. Ends when the connection does; a connection that
/// falls behind is told to reconnect (`lagged`), so it fetches them all again rather than miss one.
pub async fn forward(
    owner: &str,
    mut changes: broadcast::Receiver<Change>,
    out: tokio::sync::mpsc::Sender<Value>,
    lagged: impl Fn(),
) {
    loop {
        let change = match changes.recv().await {
            Ok(change) => change,
            Err(broadcast::error::RecvError::Lagged(_)) => return lagged(),
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if change.owner != owner {
            continue;
        }
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "_sloppod/quota",
            "params": {"credentialId": change.credential_id, "quota": change.quota},
        });
        if out.send(notification).await.is_err() {
            return;
        }
    }
}

/// Announces quotas when a reset passes: a limit that ends, or a window that starts over, changes what the quota
/// says without anything being reported. Sleeps until the earliest reset of any quota, and plans again on every
/// change, which may bring an earlier one, and every minute, for resets another replica learned of (ADR 38).
///
/// Every replica does this, and tells its own UIs. Which resets passed is read from the quotas as they stood when it
/// last looked, so a reset is found whichever replica's poll stored it; the first replica to record a reset as
/// announced announces it, so it's announced once.
pub fn announce_resets(state: &AppState) {
    let state = state.clone();
    let mut changes = state.quotas.subscribe();
    tokio::spawn(async move {
        let mut pending = Vec::new();
        let mut since = Utc::now();
        loop {
            let now = Utc::now();
            let next = match all(&state.db, now).await {
                Ok(quotas) => quotas.iter().filter_map(|(_, q)| next_reset(q)).min(),
                Err(e) => {
                    tracing::warn!(error = %e, "listing quotas for their resets");
                    None
                }
            };
            let wait = next
                .map(|at| (at - now).to_std().unwrap_or_default())
                .unwrap_or(REPLAN)
                .min(REPLAN)
                + std::time::Duration::from_secs(1);
            // Resets it couldn't record are tried again soon.
            let wait = if pending.is_empty() {
                wait
            } else {
                wait.min(RETRY_RESETS)
            };
            let closed = tokio::select! {
                _ = tokio::time::sleep(wait) => false,
                change = changes.recv() => matches!(change, Err(broadcast::error::RecvError::Closed)),
            };
            let now = Utc::now();
            match passed_since(&state.db, since, now).await {
                Ok(passed) => {
                    since = now;
                    for (owner, credential) in
                        announce_passed(&state, &mut pending, passed, now).await
                    {
                        if let Ok(fresh) = for_credential(&state.db, credential, now).await {
                            state.quotas.send(&owner, credential, fresh);
                        }
                    }
                }
                // Looked at again from the same time next round, so nothing that passed meanwhile is missed.
                Err(e) => tracing::warn!(error = %e, "listing quotas for the resets that passed"),
            }
            if closed {
                return;
            }
        }
    });
}

/// Adds the resets that passed to those pending, and announces what it can; says whose quotas changed.
async fn announce_passed(
    state: &AppState,
    pending: &mut Vec<Reset>,
    passed: Vec<(String, Reset)>,
    now: DateTime<Utc>,
) -> BTreeSet<(String, Uuid)> {
    let mut changed = BTreeSet::new();
    for (owner, reset) in passed {
        changed.insert((owner, reset.credential));
        pending.push(reset);
    }
    announce_pending(&state.db, pending, now, |event| {
        state.events.emit_unattached(event)
    })
    .await;
    changed
}

/// The resets that passed after `since`, up to `now`, with whose quota each is: read from the quotas as they stood at
/// `since`, so one stored meanwhile by any replica counts.
async fn passed_since(
    db: &sqlx::PgPool,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<(String, Reset)>> {
    let was = all(db, since).await?;
    Ok(due(&was, now)
        .flat_map(|(owner, quota)| {
            passed(owner, quota, now)
                .into_iter()
                .map(|(what, at, event)| {
                    let reset = Reset {
                        credential: quota.credential_id,
                        what,
                        at,
                        event,
                    };
                    (owner.clone(), reset)
                })
                .collect::<Vec<_>>()
        })
        .collect())
}

/// How often it plans again regardless: another replica's poll may have stored a reset this one wasn't told of.
const REPLAN: std::time::Duration = std::time::Duration::from_secs(60);

/// How soon resets it couldn't record as announced are tried again.
const RETRY_RESETS: std::time::Duration = std::time::Duration::from_secs(30);

/// A reset that passed, to announce once it's recorded.
struct Reset {
    credential: Uuid,
    what: String,
    at: DateTime<Utc>,
    event: Event,
}

/// Records each pending reset as announced, and announces those this replica is the first to record. Keeps those it
/// couldn't record, to try again, for a day: receipts go after a week, and a retry after that could announce twice.
async fn announce_pending(
    db: &sqlx::PgPool,
    pending: &mut Vec<Reset>,
    now: DateTime<Utc>,
    mut emit: impl FnMut(Event),
) {
    let mut kept = Vec::new();
    for reset in pending.drain(..) {
        match reset_announced(db, reset.credential, &reset.what, reset.at).await {
            Ok(true) => emit(reset.event),
            Ok(false) => {}
            Err(_) if reset.at < now - chrono::Duration::days(1) => {}
            Err(e) => {
                tracing::warn!(error = %e, "recording a quota reset as announced; trying again");
                kept.push(reset);
            }
        }
    }
    *pending = kept;
}

/// The planned quotas a reset of which has passed by `now`.
fn due(planned: &[(String, Quota)], now: DateTime<Utc>) -> impl Iterator<Item = &(String, Quota)> {
    planned
        .iter()
        .filter(move |(_, quota)| next_reset(quota).is_some_and(|at| at <= now))
}

/// What a planned quota's resets that passed by `now` were: each window starting over, and its limit ending.
/// Each with what reset (the window, or `limit`) and when, which it's announced once by.
fn passed(owner: &str, quota: &Quota, now: DateTime<Utc>) -> Vec<(String, DateTime<Utc>, Event)> {
    let over = |at: &Option<String>| {
        at.as_deref()
            .and_then(|at| at.parse::<DateTime<Utc>>().ok())
            .filter(|at| *at <= now)
    };
    let (id, kind, name) = (quota.credential_id, &quota.kind, &quota.name);
    let mut passed: Vec<_> = quota
        .windows
        .iter()
        .filter_map(|w| {
            let at = over(&w.resets_at)?;
            Some((
                w.window.clone(),
                at,
                events::quota_reset(owner, id, kind, name, &w.window),
            ))
        })
        .collect();
    if quota.limited
        && let Some(at) = over(&quota.resets_at)
    {
        let event = events::quota_limited(owner, id, kind, name, false, "reset", None);
        passed.push(("limit".to_owned(), at, event));
    }
    passed
}

/// The earliest reset a quota still has to come: its limit's end, or a window's.
fn next_reset(quota: &Quota) -> Option<DateTime<Utc>> {
    let parse = |at: &Option<String>| {
        at.as_deref()
            .and_then(|at| at.parse::<DateTime<Utc>>().ok())
    };
    std::iter::once(parse(&quota.resets_at))
        .chain(quota.windows.iter().map(|w| parse(&w.resets_at)))
        .flatten()
        .min()
}

/// Tells whoever follows quotas that a credential's changed.
pub async fn announce(state: &AppState, credential: &CredentialRow) {
    if let Ok(Some(quota)) = for_credential(&state.db, credential.id, Utc::now()).await {
        state
            .quotas
            .send(&credential.owner, credential.id, Some(quota));
    }
}

async fn record(
    state: &AppState,
    lease: Option<&sloppod_db::jobs::Lease>,
    credential: Uuid,
    owner: &str,
    observation: Observation,
) {
    let changed = match store_under(&state.db, lease, credential, &observation).await {
        Ok(changed) => changed,
        Err(e) => {
            tracing::warn!(%credential, error = %e, "keeping a credential's quota");
            return;
        }
    };
    if let Ok(Some(quota)) = for_credential(&state.db, credential, Utc::now()).await {
        if let Some(limited) = changed {
            state.events.emit_unattached(events::quota_limited(
                owner,
                credential,
                &quota.kind,
                &quota.name,
                limited,
                "reported",
                observation.resets_at.filter(|_| limited),
            ));
        }
        state.quotas.send(owner, credential, Some(quota));
    }
}

/// A `usage_update` from a session's agent: Claude Code's carry the rate limits of the Claude subscription the
/// session used: `attached`, the one last attached to its requests when it came (ADR 29, #252), and `at`, when it
/// came, are both taken before anything here waits.
pub async fn seen(
    state: &AppState,
    session: Uuid,
    update: Value,
    at: DateTime<Utc>,
    attached: Option<Uuid>,
) {
    let Some(observation) = from_claude(&update["_meta"]["_claude/rateLimit"], at) else {
        return;
    };
    let session = match db::get_session(&state.db, session).await {
        // On an endpoint's model, what Claude Code reports isn't about a Claude account (#461).
        Ok(Some(row))
            if crate::endpoint::EndpointModel::parse(row.model.as_deref().unwrap_or_default())
                .is_some() =>
        {
            return;
        }
        Ok(Some(row)) => row.context(),
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%session, error = %e, "finding the Claude credential a session used");
            return;
        }
    };
    match state
        .credentials
        .used_as_of(&session, CLAUDE, attached)
        .await
    {
        Ok(Some(credential)) => {
            record(state, None, credential.id, &credential.owner, observation).await
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(session = %session.session_id, error = %e, "finding the Claude credential a session used")
        }
    }
}

/// Reads every ChatGPT login's limits, whichever sessions use it.
pub async fn read_chatgpt(state: &AppState, lease: &sloppod_db::jobs::Lease) {
    let logins = match state.credentials.of_kind(CHATGPT).await {
        Ok(logins) => logins,
        Err(e) => {
            tracing::warn!(error = %e, "listing ChatGPT logins");
            return;
        }
    };
    for login in logins {
        if !lease.current().await {
            return;
        }
        if let Err(e) = read_chatgpt_of(state, &login, Some(lease)).await {
            tracing::warn!(owner = %login.owner, credential = %login.id, error = %e, "reading a ChatGPT login's limits");
        }
    }
}

/// Reads one ChatGPT login's limits, e.g. one just added.
pub async fn read_chatgpt_login(state: &AppState, login: &CredentialRow) {
    if let Err(e) = read_chatgpt_of(state, login, None).await {
        tracing::warn!(owner = %login.owner, credential = %login.id, error = %e, "reading a ChatGPT login's limits");
    }
}

/// Reads a login's limits and keeps them; under `lease`, only while it still holds the polling job.
async fn read_chatgpt_of(
    state: &AppState,
    login: &CredentialRow,
    lease: Option<&sloppod_db::jobs::Lease>,
) -> anyhow::Result<()> {
    let Some(tokens) = state.credentials.chatgpt(login).await? else {
        return Ok(());
    };
    // When the request goes out, as for LiteLLM's spend: of two reads whose answers cross, the later sent is newer.
    let at = Utc::now();
    let usage: Value = state
        .quotas
        .http
        .get(CHATGPT_USAGE_URL)
        .bearer_auth(&tokens.access_token)
        .header("chatgpt-account-id", &tokens.account_id)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    match from_codex(&usage, at) {
        // A replica that lost the job while the request was out keeps nothing: the lease is checked where it's kept.
        Ok(Some(observation)) => record(state, lease, login.id, &login.owner, observation).await,
        Ok(None) => {}
        Err(e) => anyhow::bail!("ChatGPT's report wasn't as expected, so it's ignored: {e}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sloppod_protocol::api::{QuotaStatus, QuotaWindow};

    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn quota(name: &str, utilization: f64) -> Quota {
        Quota {
            credential_id: Uuid::nil(),
            kind: CLAUDE.into(),
            name: name.into(),
            limited: false,
            resets_at: None,
            windows: vec![QuotaWindow {
                window: "five_hour".into(),
                utilization: Some(utilization),
                resets_at: Some("2026-11-03T12:00:00Z".into()),
                status: QuotaStatus::Allowed,
            }],
            observed_at: "2026-11-03T10:00:00Z".into(),
        }
    }

    #[test]
    fn a_passed_reset_is_an_event_for_each_window_and_the_limit() {
        let mut limited = quota("work", 1.0);
        limited.limited = true;
        limited.resets_at = Some("2026-11-03T12:00:00Z".into());
        limited.windows.push(QuotaWindow {
            window: "seven_day".into(),
            utilization: Some(0.5),
            resets_at: Some("2026-11-08T00:00:00Z".into()),
            status: QuotaStatus::Allowed,
        });
        assert!(passed("dev", &limited, at("2026-11-03T11:59:00Z")).is_empty());

        let passed = passed("dev", &limited, at("2026-11-03T12:00:01Z"));
        let what: Vec<_> = passed
            .iter()
            .map(|(what, at, _)| (what.as_str(), *at))
            .collect();
        let noon = at("2026-11-03T12:00:00Z");
        assert_eq!(what, [("five_hour", noon), ("limit", noon)]);
        let events: Vec<_> = passed.iter().map(|(_, _, e)| e.attributes()).collect();
        assert_eq!(events.len(), 2, "the five-hour window and the limit");
        assert_eq!(events[0]["sloppod.quota.window"].as_str(), "five_hour");
        assert_eq!(events[0]["sloppod.credential.owner"].as_str(), "dev");
        assert_eq!(events[0]["sloppod.credential.name"].as_str(), "work");
        assert_eq!(events[1]["sloppod.quota.why"].as_str(), "reset");
    }

    #[tokio::test]
    async fn a_quota_change_reaches_its_owner_s_connections_and_no_one_else_s() {
        let quotas = Quotas::new().unwrap();
        let (out, mut ours) = tokio::sync::mpsc::channel(8);
        let forwarding = tokio::spawn(forward("dev", quotas.subscribe(), out, || {}));
        let gone = Uuid::from_u128(7);
        quotas.send("someone-else", Uuid::nil(), Some(quota("theirs", 0.9)));
        quotas.send("dev", Uuid::nil(), Some(quota("work", 0.4)));
        quotas.send("dev", gone, None);

        let first = ours.recv().await.unwrap();
        assert_eq!(first["method"], "_sloppod/quota");
        assert_eq!(first["params"]["quota"]["name"], "work");
        assert_eq!(first["params"]["quota"]["windows"][0]["utilization"], 0.4);
        // A credential that's gone takes its quota with it.
        let second = ours.recv().await.unwrap();
        assert_eq!(
            second["params"],
            serde_json::json!({"credentialId": gone, "quota": null})
        );
        assert!(ours.try_recv().is_err(), "nothing of anyone else's");

        // The connection ending ends it.
        drop(ours);
        quotas.send("dev", Uuid::nil(), Some(quota("work", 0.5)));
        forwarding.await.unwrap();
    }

    #[tokio::test]
    async fn a_connection_that_falls_behind_is_told_to_reconnect() {
        let quotas = Quotas::new().unwrap();
        let changes = quotas.subscribe();
        for i in 0..100 {
            quotas.send(
                "dev",
                Uuid::nil(),
                Some(quota("work", f64::from(i) / 100.0)),
            );
        }
        let (out, _ours) = tokio::sync::mpsc::channel(256);
        let lagged = std::sync::atomic::AtomicBool::new(false);
        forward("dev", changes, out, || {
            lagged.store(true, std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert!(lagged.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_reset_that_passed_before_a_change_woke_it_is_still_announced() {
        // Account A's window resets at noon; a report for account B wakes the task half a second later, inside the
        // second it would have slept past the reset.
        let a = ("dev".to_owned(), quota("a", 0.9));
        let mut b = ("dev".to_owned(), quota("b", 0.1));
        b.1.credential_id = Uuid::from_u128(2);
        b.1.windows[0].resets_at = Some("2026-11-03T15:00:00Z".into());
        let planned = [a, b];
        let woken = at("2026-11-03T12:00:00.500Z");
        let due: Vec<_> = due(&planned, woken).map(|(_, q)| q.name.as_str()).collect();
        assert_eq!(due, ["a"]);
        assert_eq!(super::due(&planned, at("2026-11-03T11:59:59Z")).count(), 0);
    }

    #[test]
    fn the_next_reset_is_the_earliest_still_to_come() {
        let mut limited = quota("work", 1.0);
        assert_eq!(next_reset(&limited), Some(at("2026-11-03T12:00:00Z")));
        limited.resets_at = Some("2026-11-03T11:00:00Z".into());
        assert_eq!(next_reset(&limited), Some(at("2026-11-03T11:00:00Z")));
        limited.resets_at = None;
        limited.windows[0].resets_at = None;
        assert_eq!(next_reset(&limited), None);
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_reset_it_couldnt_record_is_announced_once_the_database_is_back(db: sqlx::PgPool) {
        let now = Utc::now();
        let credential = Uuid::now_v7();
        let reset = || Reset {
            credential,
            what: "five_hour".into(),
            at: now,
            event: events::quota_reset("dev", credential, CLAUDE, "work", "five_hour"),
        };
        let down = sqlx::postgres::PgPoolOptions::new()
            .connect_with((*db.connect_options()).clone())
            .await
            .unwrap();
        down.close().await;
        let mut announced = 0;
        let mut pending = vec![reset()];
        announce_pending(&down, &mut pending, now, |_| announced += 1).await;
        assert_eq!((announced, pending.len()), (0, 1), "kept to try again");

        announce_pending(&db, &mut pending, now, |_| announced += 1).await;
        assert_eq!((announced, pending.len()), (1, 0));
        // Another replica that saw it too doesn't announce it again.
        let mut other = vec![reset()];
        announce_pending(&db, &mut other, now, |_| announced += 1).await;
        assert_eq!((announced, other.len()), (1, 0));
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_reset_another_replica_stored_is_found_after_it_passes(db: sqlx::PgPool) {
        // This replica last looked at `since`; the poller, on another replica, stored a window resetting a minute later
        // and stopped before it passed.
        let since = Utc::now();
        let credential = sloppod_db::test_util::credential(&db, "dev", "claude").await;
        let observation = Observation {
            observed_at: since + chrono::Duration::seconds(5),
            limited: false,
            resets_at: None,
            windows: [(
                "five_hour".to_owned(),
                Window {
                    utilization: Some(0.9),
                    resets_at: Some(since + chrono::Duration::minutes(1)),
                    status: QuotaStatus::Allowed,
                },
            )]
            .into(),
        };
        store(&db, credential, &observation).await.unwrap();
        let before = passed_since(&db, since, since + chrono::Duration::seconds(30))
            .await
            .unwrap();
        assert!(before.is_empty(), "not yet");
        let after = passed_since(&db, since, since + chrono::Duration::minutes(2))
            .await
            .unwrap();
        let found: Vec<_> = after
            .iter()
            .map(|(owner, r)| (owner.as_str(), r.credential, r.what.as_str()))
            .collect();
        assert_eq!(found, [("dev", credential, "five_hour")]);
    }
}
