//! Usage limits: telling a turn that failed on the account's usage limit from other failures, carrying on with the
//! next account on the session's grant (#252), and when a session whose accounts are all limited tries again (#251).
//! What the agents report about the limits themselves is kept by `quota` (#140).

use chrono::{DateTime, Utc};
use uuid::Uuid;

use sloppod_contracts::SessionContext;
use sqlx::PgPool;

use crate::credentials::{Account, CHATGPT, CredentialRow, Credentials};
use crate::events::Events;
use crate::quota;
use crate::{AppState, db};
pub use sloppod_session::limits::{Next, wait_until};

/// The session's agent's kind of account, and the session, for looking up its accounts.
async fn of_session(state: &AppState, session: Uuid) -> Option<(String, SessionContext)> {
    let row = db::get_session(&state.db, session).await.ok()??;
    let kind = state.agents.get(&row.agent)?.credential().kind;
    Some((kind, row.context()))
}

/// After a session's turn failed at `at`: when the error is the model's provider refusing the account the session sent
/// ([`crate::credentials::is_refusal`]), the account attached to its requests then is kept as refused, and none if
/// that isn't known. An endpoint's model's errors aren't about the owner's accounts (#461).
pub async fn turn_failed(state: &AppState, session: Uuid, error: &str, at: DateTime<Utc>) {
    if !crate::credentials::is_refusal(error) {
        return;
    }
    let row = match db::get_session(&state.db, session).await {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%session, error = %e, "finding the account a failed turn used");
            return;
        }
    };
    if crate::endpoint::EndpointModel::parse(row.model.as_deref().unwrap_or_default()).is_some() {
        return;
    }
    let Some(kind) = state.agents.get(&row.agent).map(|a| a.credential().kind) else {
        return;
    };
    let attached = match state
        .credentials
        .attached_as_of(&session.to_string(), &kind, at)
        .await
    {
        Ok(Some(attached)) => attached,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%session, error = %e, "finding the account a failed turn used");
            return;
        }
    };
    match state
        .credentials
        .owned(&row.owner, &kind, &attached.to_string())
        .await
    {
        // Given a new secret around then: the refusal may be the old one's.
        Ok(Some(used)) if crate::credentials::replaced_since(&used, at) => {}
        Ok(Some(used)) => {
            state
                .credentials
                .keep_standing(used.id, &used.secret, Some(error))
                .await
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(%session, error = %e, "finding the account a failed turn used"),
    }
}

/// A line for each account the session's agent would use that its provider refuses ([`crate::credentials::rejected`]),
/// for the session's start and `list_grants`: turns on it fail until the owner mends it.
pub async fn refused_accounts(state: &AppState, session: &db::SessionRow) -> Vec<String> {
    if crate::endpoint::EndpointModel::parse(session.model.as_deref().unwrap_or_default()).is_some()
    {
        return Vec::new();
    }
    let Some(kind) = state
        .agents
        .get(&session.agent)
        .map(|a| a.credential().kind)
    else {
        return Vec::new();
    };
    let accounts = match state.credentials.accounts(&session.context(), &kind).await {
        Ok(accounts) => accounts,
        Err(e) => {
            tracing::warn!(session = %session.id, error = %e, "listing a session's accounts");
            return Vec::new();
        }
    };
    accounts
        .iter()
        .filter_map(|account| {
            let refused = crate::credentials::rejected(account)?;
            Some(format!(
                "The {} {} was refused by its provider at {} ({}): requests with it fail until the owner signs in again \
                 and replaces its secret in sloppod's Settings, or puts another account first on this session's grant.",
                noun(&kind),
                account.name,
                refused.at,
                refused.reason
            ))
        })
        .collect()
}

fn noun(kind: &str) -> &'static str {
    match kind {
        CHATGPT => "ChatGPT login",
        _ => "Claude account",
    }
}

/// How long the limit of a session's accounts lasts.
#[derive(Debug, PartialEq)]
pub enum Lasts {
    /// One of them isn't limited.
    Not,
    /// Until the earliest reset of theirs.
    Until(DateTime<Utc>),
    /// No reset is known.
    Unknown,
}

/// Until the earliest reset among a session's accounts, when none can serve its model ([`quota::limit_for`]). A limit
/// whose reset isn't known counts as resetting when it's tried again ([`quota::PROBE_AFTER`] after it was reported).
pub async fn lasts(
    credentials: &Credentials,
    db: &PgPool,
    kind: &str,
    session: &SessionContext,
    now: DateTime<Utc>,
) -> Option<Lasts> {
    let accounts = credentials.accounts(session, kind).await.ok()?;
    let model = credentials.session_model(&session.session_id).await.ok()?;
    let mut earliest: Option<DateTime<Utc>> = None;
    for account in accounts {
        let quota = quota::for_credential(db, account.id, now).await.ok()?;
        match quota.and_then(|q| quota::limit_for(&q, model.as_deref())) {
            None => return Some(Lasts::Not),
            Some(limit) => {
                if let Some(reset) = limit.resets_at {
                    earliest = Some(earliest.map_or(reset, |e: DateTime<Utc>| e.min(reset)));
                }
            }
        }
    }
    Some(earliest.map_or(Lasts::Unknown, Lasts::Until))
}

/// When a session waiting for its usage limit carries on: now if one of its accounts isn't limited, else just after
/// the earliest known reset of theirs; `None` when none is known.
async fn wait_for(
    state: &AppState,
    kind: &str,
    session: &SessionContext,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match lasts(&state.credentials, &state.db, kind, session, now).await? {
        Lasts::Not => Some(now),
        Lasts::Until(reset) => Some(wait_until(Some(reset), now)),
        Lasts::Unknown => None,
    }
}

/// When a session whose last turn ended at its usage limit, though it isn't waiting for it, is to carry on: its
/// transcript ends in the agent's limit message ([`sloppod_db::history::ends_at_limit`]), which the hub missed, so nothing
/// would wake it. Now if one of its accounts isn't limited any more, else after the earliest reset of theirs. `None`
/// for a session that didn't end there, is waiting already, or is on an endpoint's model, whose limits aren't its
/// owner's accounts' (#461). An error when its transcript can't be read.
pub async fn missed(
    state: &AppState,
    session: &db::SessionRow,
) -> sqlx::Result<Option<DateTime<Utc>>> {
    if session.limited_until.is_some()
        || crate::endpoint::EndpointModel::parse(session.model.as_deref().unwrap_or_default())
            .is_some()
        || !sloppod_db::history::ends_at_limit(&state.db, session.id).await?
    {
        return Ok(None);
    }
    let now = Utc::now();
    let Some((kind, context)) = of_session(state, session.id).await else {
        return Ok(Some(wait_until(None, now)));
    };
    Ok(Some(
        wait_for(state, &kind, &context, now)
            .await
            .unwrap_or_else(|| wait_until(None, now)),
    ))
}

/// The notice a session that moved to another account carries on with.
fn fallback_notice(kind: &str, from: &CredentialRow, to: &CredentialRow) -> String {
    format!(
        "sloppod: this session's {} {} hit its usage limit; carrying on with {}. Carry on where you left off.",
        noun(kind),
        from.name,
        to.name
    )
}

/// After a session's turn failed on its usage limit: the account it used then, kept as limited, and the next on its
/// grant that can serve the session's model, if there is one. The account used is the one last attached to its
/// requests, not the one that would be chosen now, which a quota report from that turn may already have moved on.
/// It isn't kept as limited when its quota says a window counting the session's model alone ran out, which other
/// models' sessions don't wait for. Marking it limited is recorded in `events`.
pub async fn fall_back(
    credentials: &Credentials,
    db: &PgPool,
    events: &Events,
    session: &SessionContext,
    kind: &str,
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> sqlx::Result<(Option<CredentialRow>, Option<CredentialRow>)> {
    let Some(used) = credentials.used(session, kind).await? else {
        return Ok((None, None));
    };
    let model = credentials.session_model(&session.session_id).await?;
    let model_refused = quota::for_credential(db, used.id, now)
        .await?
        .is_some_and(|q| !q.limited && quota::limit_for(&q, model.as_deref()).is_some());
    if !model_refused && quota::mark_limited(db, used.id, reset, now).await? {
        events.emit_unattached(crate::events::quota_limited(
            &used.owner,
            used.id,
            &used.kind,
            &used.name,
            true,
            "failed_turn",
            Some(quota::limited_until(reset, now)),
        ));
    }
    let next = match credentials.account(session, kind).await? {
        Account::Found(next)
            if next.id != used.id
                && !quota::is_limited_for(db, next.id, model.as_deref(), now).await? =>
        {
            Some(next)
        }
        _ => None,
    };
    Ok((Some(used), next))
}

/// A session's turn hit its usage limit (#251, #252). The account it used is kept as limited, until `reset` when the
/// turn's error named it, and if another account on its grant isn't,
/// the session carries on with that one at once: the authorizer attaches it from the next
/// request. Otherwise it waits for the earliest reset, and a review round it works on stops running out of time from
/// now, kept at once so a restart doesn't lose the wait.
pub async fn hit(state: &AppState, session: Uuid, reset: Option<DateTime<Utc>>) -> Next {
    let now = Utc::now();
    if let Ok(Some(row)) = db::get_session(&state.db, session).await
        && crate::endpoint::EndpointModel::parse(row.model.as_deref().unwrap_or_default()).is_some()
    {
        return Next::Failed(
            "the model endpoint refused the request: its budget or rate limit".into(),
        );
    }
    let Some((kind, context)) = of_session(state, session).await else {
        return wait(state, session, reset).await;
    };
    match fall_back(
        &state.credentials,
        &state.db,
        &state.events,
        &context,
        &kind,
        reset,
        now,
    )
    .await
    {
        Ok((Some(used), next)) => {
            quota::announce(state, &used).await;
            if let Some(next) = next {
                tracing::info!(%session, from = %used.id, to = %next.id, "the session's account hit its usage limit; it carries on with the next");
                state
                    .events
                    .emit(session, crate::events::fell_back(&kind, used.id, next.id));
                return Next::Fallback(fallback_notice(&kind, &used, &next));
            }
        }
        Ok((None, _)) => {}
        Err(e) => tracing::warn!(%session, error = %e, "finding an account to fall back to"),
    }
    let until = match lasts(&state.credentials, &state.db, &kind, &context, now).await {
        Some(Lasts::Until(until)) => Some(until),
        _ => reset,
    };
    wait(state, session, until).await
}

async fn wait(state: &AppState, session: Uuid, reset: Option<DateTime<Utc>>) -> Next {
    if let Err(e) = db::pause_reviewer(&state.db, session, Utc::now()).await {
        tracing::warn!(%session, error = %e, "pausing the review a session works on");
    }
    Next::Wait(reset)
}

/// A session's model grant has other accounts, or in another order (ADR 20, 29): a session waiting for its usage
/// limit waits for its accounts' earliest reset instead, and carries on now if one of them isn't limited.
pub async fn switched(state: &AppState, session: Uuid) {
    let Some((kind, context)) = of_session(state, session).await else {
        return;
    };
    if let Some(until) = wait_for(state, &kind, &context, Utc::now()).await {
        state.hub.move_limit(session, until).await;
    }
}

/// Keeps the sessions waiting for a usage limit in step with their accounts' quotas: one whose accounts are all
/// limited until known times waits until just after the earliest, and one with an account that isn't limited any
/// more carries on now. Each replica keeps the sessions it owns (ADR 38), which hold their waits.
pub fn follow_quotas(state: &AppState) {
    let state = state.clone();
    let mut changes = state.quotas.subscribe();
    tokio::spawn(async move {
        loop {
            let change = match changes.recv().await {
                Ok(change) => change,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let waiting = match db::limited_sessions(&state.db).await {
                Ok(waiting) => waiting,
                Err(e) => {
                    tracing::warn!(error = %e, "listing sessions waiting for their usage limit");
                    continue;
                }
            };
            for (id, _) in state.hub.owned(waiting, |(s, _)| *s).await {
                let Some((kind, context)) = of_session(&state, id).await else {
                    continue;
                };
                if context.owner != change.owner {
                    continue;
                }
                let uses = state
                    .credentials
                    .accounts(&context, &kind)
                    .await
                    .is_ok_and(|accounts| accounts.iter().any(|a| a.id == change.credential_id));
                if !uses {
                    continue;
                }
                if let Some(until) = wait_for(&state, &kind, &context, Utc::now()).await {
                    state.hub.move_limit(id, until).await;
                }
            }
        }
    });
}
