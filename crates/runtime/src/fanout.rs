//! Hearing what the other replicas tell this one (ADR 38, "Pushes"), and passing it on to the in-process channels this
//! replica's own changes go to: sessions to its UIs' session lists, quotas and spend to their meters, webhook
//! deliveries to what watches GitHub, proposals, highlights and secret requests to the UIs following their sessions
//! here, and tool changes to the agents' `/mcp` streams here. Something unheard has the UIs read everything again, and
//! what watches GitHub look at everything.

use chrono::Utc;
use sloppod_db::fanout::{Heard, Listener, Signal};

use crate::AppState;
use crate::webhooks;

/// Listens to the other replicas for as long as the runtime runs.
pub async fn listen(state: AppState) {
    let mut listener = loop {
        match Listener::connect(&state.db, state.replica).await {
            Ok(listener) => break listener,
            Err(e) => {
                tracing::warn!(error = %e, "listening to the other replicas");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        }
    };
    // What this replica's UIs and streams read before it listened may have changed meanwhile: they may have come
    // while it started listening, which runs beside serving them.
    missed(&state).await;
    loop {
        match listener.next().await {
            Heard::Signal(signal) => heard(&state, signal).await,
            Heard::Missed => missed(&state).await,
        }
    }
}

async fn heard(state: &AppState, signal: Signal) {
    match signal {
        Signal::Session { id } => state.hub.touched_elsewhere(id),
        Signal::Quota { owner, credential } => {
            match crate::quota::for_credential(&state.db, credential, Utc::now()).await {
                Ok(quota) => state.quotas.heard(&owner, credential, quota),
                Err(e) => {
                    tracing::warn!(%credential, error = %e, "reading a quota another replica changed");
                    // The meters read them all again instead.
                    state.fanout.tell_missed();
                }
            }
        }
        Signal::Proposal { id } => proposal_heard(&state.db, &state.hub, id).await,
        Signal::Highlight { session, id } => {
            match crate::db::get_highlight(&state.db, session, id).await {
                Ok(Some(row)) => state.hub.highlight_elsewhere(&row.to_api()),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(highlight = %id, error = %e, "reading a highlight another replica changed")
                }
            }
        }
        Signal::SecretRequest { session, id } => {
            match sloppod_db::secrets::get(&state.db, session, id).await {
                Ok(Some(row)) => state.hub.secret_request_elsewhere(&row.to_api()),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(request = %id, error = %e, "reading a secret request another replica changed")
                }
            }
        }
        Signal::Claimed { session } => state.hub.claimed_elsewhere(session),
        Signal::Spend { owner } => state.spending.heard(owner),
        Signal::Tools { session } => crate::mcp::tools_changed_here(state, session).await,
        Signal::Everything => missed(state).await,
        delivery => {
            if let Some(event) = webhooks::Event::from_signal(delivery) {
                state.github_events.heard(event);
            }
        }
    }
}

/// Tells the UIs here what another replica changed of proposal `id`, as it is now.
pub(crate) async fn proposal_heard(
    db: &sqlx::PgPool,
    hub: &sloppod_session::session::Hub,
    id: uuid::Uuid,
) {
    match crate::db::get_proposal(db, id).await {
        Ok(Some(row)) => hub.proposal_elsewhere(&row.to_api()),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(proposal = %id, error = %e, "reading a proposal another replica changed")
        }
    }
}

async fn missed(state: &AppState) {
    tracing::info!("something from the other replicas went unheard; reading everything again");
    state.fanout.tell_missed();
    state.github_events.missed();
    for session in state.tool_streams.sessions() {
        crate::mcp::tools_changed_here(state, session).await;
    }
}
