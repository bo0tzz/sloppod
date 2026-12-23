//! What's left of each inference credential's usage limits (#140). Claude Code reports a Claude subscription's in its
//! sessions' `usage_update`s; a ChatGPT login's are read from ChatGPT, not from the quota reports codex-acp sends
//! since 2.14. Reading and keeping the reports is `sloppod_accounts::quota`'s, re-exported here.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sloppod_protocol::api::{ResetOutcome, UseReset, UsedReset};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::credentials::{CHATGPT, CLAUDE, ChatGptTokens, CredentialRow};
use crate::events::{self, Event};
use crate::{AppState, db};

pub use sloppod_accounts::quota::*;
pub use sloppod_state::quota::{Change, Quotas};

/// Where the Codex CLI reads a ChatGPT login's limits.
const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Where the Codex CLI lists the resets of its limits a ChatGPT login holds.
const CHATGPT_RESETS_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";

/// How long a login's listed resets are kept rather than listed again, while it holds as many as when they were.
const RESETS_LISTED_FOR: chrono::Duration = chrono::Duration::hours(1);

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
/// says without anything being reported. Sleeps until the earliest reset not yet announced, and looks again on every
/// change, which may bring an earlier one, and every minute, for resets another replica's poll stored (ADR 38).
///
/// Every replica does this. The resets are kept as quotas are stored (`quota_resets`), and each is taken to announce
/// by the first replica to look once it has passed; every replica tells its own UIs of the quotas that reset.
pub fn announce_resets(state: &AppState) {
    let state = state.clone();
    let mut changes = state.quotas.subscribe();
    tokio::spawn(async move {
        // The resets this replica has told its UIs of, within [`LOOK_BACK`].
        let mut told = HashSet::new();
        loop {
            let now = Utc::now();
            let next = match next_reset_due(&state.db, now).await {
                Ok(next) => next,
                Err(e) => {
                    tracing::warn!(error = %e, "looking up the next quota reset");
                    None
                }
            };
            let wait = next
                .map(|at| (at - now).to_std().unwrap_or_default())
                .unwrap_or(REPLAN)
                .min(REPLAN)
                + std::time::Duration::from_secs(1);
            let closed = tokio::select! {
                _ = tokio::time::sleep(wait) => false,
                change = changes.recv() => matches!(change, Err(broadcast::error::RecvError::Closed)),
            };
            let now = Utc::now();
            match take_due_resets(&state.db, now).await {
                Ok(due) => {
                    for reset in &due {
                        state.events.emit_unattached(reset_event(reset));
                    }
                }
                // Taken again next time: nothing was marked announced.
                Err(e) => tracing::warn!(error = %e, "taking the quota resets that passed"),
            }
            match reset_between(&state.db, now - LOOK_BACK, now).await {
                Ok(reset) => {
                    told.retain(|(_, at)| *at > now - LOOK_BACK);
                    // Every replica looks for itself, so this one tells only its own UIs.
                    for (owner, credential, at) in reset {
                        if told.contains(&(credential, at)) {
                            continue;
                        }
                        match for_credential(&state.db, credential, now).await {
                            Ok(fresh) => {
                                state.quotas.heard(&owner, credential, fresh);
                                told.insert((credential, at));
                            }
                            // Told next time: it's still within the look back.
                            Err(e) => tracing::warn!(error = %e, "reading a quota that reset"),
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "listing the quotas that reset"),
            }
            if closed {
                return;
            }
        }
    });
}

/// How often it looks again regardless: another replica's poll may have stored a reset this one wasn't told of.
const REPLAN: std::time::Duration = std::time::Duration::from_secs(60);

/// How far back it looks for resets to tell its UIs of: one whose quota couldn't be read is tried again meanwhile, and
/// one stored after it looked, of a time it had looked past already, is still found.
const LOOK_BACK: chrono::Duration = chrono::Duration::minutes(10);

/// The event a reset that passed is announced by: a window starting over, or a limit ending.
fn reset_event(reset: &DueReset) -> Event {
    let (owner, id, kind, name) = (&reset.owner, reset.credential_id, &reset.kind, &reset.name);
    if reset.what == LIMIT {
        events::quota_limited(owner, id, kind, name, false, "reset", None)
    } else {
        events::quota_reset(owner, id, kind, name, &reset.what, "due")
    }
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
    let stored = match store_under(&state.db, lease, credential, &observation).await {
        Ok(stored) => stored,
        Err(e) => {
            tracing::warn!(%credential, error = %e, "keeping a credential's quota");
            return;
        }
    };
    if let Ok(Some(quota)) = for_credential(&state.db, credential, Utc::now()).await {
        // Found under the quota row's lock, so once, by whichever replica stored the report (ADR 38).
        for window in &stored.started_over {
            state.events.emit_unattached(events::quota_reset(
                owner,
                credential,
                &quota.kind,
                &quota.name,
                window,
                "early",
            ));
        }
        if let Some(limited) = stored.limit {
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
        Ok(Some(credential)) if crate::credentials::replaced_since(&credential, at) => {
            record(state, None, credential.id, &credential.owner, observation).await
        }
        Ok(Some(credential)) => {
            // Anthropic answered with the account's limits, so it takes the account.
            state
                .credentials
                .keep_standing(credential.id, &credential.secret, None)
                .await;
            record(state, None, credential.id, &credential.owner, observation).await
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(session = %session.session_id, error = %e, "finding the Claude credential a session used")
        }
    }
}

/// Reads every ChatGPT login's limits, whichever sessions use it. Says whether it got through the logins; one login that
/// can't be read is logged and doesn't stop the others.
pub async fn read_chatgpt(state: &AppState, lease: &sloppod_db::jobs::Lease) -> bool {
    let logins = match state.credentials.of_kind(CHATGPT).await {
        Ok(logins) => logins,
        Err(e) => {
            tracing::warn!(error = %e, "listing ChatGPT logins");
            return false;
        }
    };
    for login in logins {
        match lease.check().await {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                tracing::warn!(error = %e, "checking the ChatGPT polling job's lease");
                return false;
            }
        }
        if let Err(e) = read_chatgpt_of(state, &login, Some(lease)).await {
            tracing::warn!(owner = %login.owner, credential = %login.id, error = %e, "reading a ChatGPT login's limits");
        }
    }
    true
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
    let response = state
        .quotas
        .http
        .get(CHATGPT_USAGE_URL)
        .bearer_auth(&tokens.access_token)
        .header("chatgpt-account-id", &tokens.account_id)
        .send()
        .await?;
    let status = response.status();
    // Read before the lease is checked below, so a slow body can't outlast it.
    let (refusal, response) = match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            (Some(crate::credentials::refusal(response).await), None)
        }
        _ => (None, Some(response)),
    };
    // What ChatGPT said is about the login as it was read, unless a refresh just now changed it (and so worked), and only
    // while this replica still holds the polling job (ADR 38).
    let sent = state
        .credentials
        .reveal(login)
        .ok()
        .and_then(|secret| serde_json::from_str::<ChatGptTokens>(&secret).ok())
        .is_some_and(|stored| stored.access_token == tokens.access_token)
        .then_some(login.secret.as_slice());
    let holds = match lease {
        Some(lease) => lease.check().await?,
        None => true,
    };
    let sent = sent.filter(|_| holds);
    let Some(response) = response else {
        let refusal = refusal.unwrap_or_default();
        let why = format!("ChatGPT refused the login when reading its limits ({refusal})");
        if let Some(sent) = sent {
            state
                .credentials
                .keep_standing(login.id, sent, Some(&why))
                .await;
        }
        anyhow::bail!(why);
    };
    let usage: Value = response.error_for_status()?.json().await?;
    if let Some(sent) = sent {
        state.credentials.keep_standing(login.id, sent, None).await;
    }
    match from_codex(&usage, at) {
        // A replica that lost the job while the request was out keeps nothing: the lease is checked where it's kept.
        Ok(Some(mut observation)) => {
            list_resets(state, login, &tokens, &mut observation).await;
            record(state, lease, login.id, &login.owner, observation).await
        }
        Ok(None) => {}
        Err(e) => anyhow::bail!("ChatGPT's report wasn't as expected, so it's ignored: {e}"),
    }
    Ok(())
}

/// Lists the resets a login holds, which its usage report counts, into `observation`: only when it holds some, and
/// not while a list of as many read lately is kept. One that can't be read leaves them counted but not listed.
async fn list_resets(
    state: &AppState,
    login: &CredentialRow,
    tokens: &ChatGptTokens,
    observation: &mut Observation,
) {
    let Some(banked) = observation
        .banked
        .as_mut()
        .filter(|banked| banked.count > 0)
    else {
        return;
    };
    match kept_banked(&state.db, login.id).await {
        Ok(Some((kept, at)))
            if kept.count == banked.count
                && kept.resets.len() == kept.count as usize
                && observation.observed_at - at < RESETS_LISTED_FOR =>
        {
            // Saying nothing of them keeps them, as read when they were listed, so they're listed again an hour on.
            observation.banked = None;
            return;
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(credential = %login.id, error = %e, "reading a login's kept resets")
        }
    }
    let windows: Vec<String> = observation.windows.keys().cloned().collect();
    let listed = async {
        let list: Value = state
            .quotas
            .http
            .get(CHATGPT_RESETS_URL)
            .bearer_auth(&tokens.access_token)
            .header("chatgpt-account-id", &tokens.account_id)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let resets = from_codex_resets(&list, &windows).map_err(anyhow::Error::msg)?;
        // A reset granted or used between the two reads would be listed against the wrong count.
        let listed_count = list["available_count"].as_u64();
        if listed_count != Some(u64::from(banked.count)) || resets.len() > banked.count as usize {
            anyhow::bail!("the list holds a different count than the usage report");
        }
        Ok(resets)
    };
    match listed.await {
        Ok(resets) => banked.resets = resets,
        Err(e) => {
            tracing::warn!(owner = %login.owner, credential = %login.id, error = %e, "listing a ChatGPT login's resets")
        }
    }
}

/// Where the Codex CLI uses one of a ChatGPT login's resets.
const CHATGPT_USE_RESET_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";

/// Why the owner's reset wasn't used, or may not have been.
#[derive(Debug, thiserror::Error)]
pub enum NotUsed {
    #[error("only a ChatGPT login's resets can be used")]
    NotChatGpt,
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Provider(#[from] sloppod_accounts::resets::UseFailed),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Uses one of the resets of its limits a ChatGPT login holds, as its owner asked: the one `request` names, or the
/// one ChatGPT chooses. Then reads the login's usage again at once, so a limit the reset ended ends now:
/// the sessions waiting on it carry on (`limits::follow_quotas`) and the login is attached again. Never an agent's
/// or autopilot's call: a used reset can't be got back.
pub async fn use_reset(
    state: &AppState,
    login: &CredentialRow,
    request: &UseReset,
) -> Result<UsedReset, NotUsed> {
    if login.kind != CHATGPT {
        return Err(NotUsed::NotChatGpt);
    }
    let id = request.redeem_request_id.trim();
    if id.is_empty() || id.len() > 128 {
        return Err(NotUsed::Invalid(
            "`redeem_request_id` must be 1 to 128 characters".into(),
        ));
    }
    // Never chosen here: a retry of the same request has to send ChatGPT the same one, and what's kept changes as the
    // login is read again after each try. Without one, ChatGPT chooses.
    let credit = match &request.credit_id {
        Some(credit) if credit.is_empty() => {
            return Err(NotUsed::Invalid("`credit_id` is empty".into()));
        }
        credit => credit.clone(),
    };
    let Some(tokens) = state.credentials.chatgpt(login).await? else {
        return Err(NotUsed::Invalid("the login has no tokens to use".into()));
    };
    let used = sloppod_accounts::resets::use_chatgpt_reset(
        &state.quotas.http,
        CHATGPT_USE_RESET_URL,
        &tokens.access_token,
        &tokens.account_id,
        id,
        credit.as_deref(),
    )
    .await;
    let (outcome, windows_reset) = match &used {
        Ok((outcome, windows)) => (outcome_name(*outcome), *windows),
        Err(_) => ("failed", 0),
    };
    state.events.emit_unattached(events::quota_reset_used(
        &login.owner,
        login.id,
        &login.kind,
        &login.name,
        outcome,
        windows_reset,
    ));
    // Read again whatever it said: a reset may have been used even by a request whose answer was lost, and one the
    // provider says there's none of means the count kept is stale. A read that stored nothing leaves the quota kept
    // from before, which isn't the answer.
    let reading = Utc::now();
    read_chatgpt_login(state, login).await;
    let (outcome, windows_reset) = used?;
    // The outcome is known whatever the lookup does: a failed one only leaves the quota out.
    let quota = match for_credential(&state.db, login.id, Utc::now()).await {
        Ok(quota) => quota,
        Err(e) => {
            tracing::warn!(credential = %login.id, error = %e, "reading a quota after using a reset");
            None
        }
    }
    .filter(|quota| DateTime::parse_from_rfc3339(&quota.observed_at).is_ok_and(|at| at >= reading));
    Ok(UsedReset {
        outcome,
        windows_reset,
        quota,
    })
}

fn outcome_name(outcome: ResetOutcome) -> &'static str {
    match outcome {
        ResetOutcome::Reset => "reset",
        ResetOutcome::AlreadyRedeemed => "already_redeemed",
        ResetOutcome::NothingToReset => "nothing_to_reset",
        ResetOutcome::NoCredit => "no_credit",
    }
}

#[cfg(test)]
mod tests {
    use sloppod_protocol::api::{Quota, QuotaStatus, QuotaWindow};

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
                started_at: None,
                projected: None,
                runs_out_at: None,
                refused: false,
            }],
            observed_at: "2026-11-03T10:00:00Z".into(),
            banked_resets: None,
        }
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
    fn a_reset_is_announced_as_its_window_starting_over_or_its_limit_ending() {
        let reset = |what: &str| DueReset {
            credential_id: Uuid::nil(),
            owner: "dev".into(),
            kind: CLAUDE.into(),
            name: "work".into(),
            what: what.into(),
            resets_at: at("2026-11-03T12:00:00Z"),
        };
        let window = reset_event(&reset("five_hour")).attributes();
        assert_eq!(window["sloppod.quota.window"].as_str(), "five_hour");
        assert_eq!(window["sloppod.credential.owner"].as_str(), "dev");
        assert_eq!(window["sloppod.credential.name"].as_str(), "work");
        let limit = reset_event(&reset(LIMIT)).attributes();
        assert_eq!(limit["sloppod.quota.why"].as_str(), "reset");
    }
}
