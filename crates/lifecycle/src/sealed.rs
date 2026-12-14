//! Delivering the sealed files a session asked for (ADR 36) to its pod over the supervisor link, and telling its agent
//! once they're written; asking for and sealing them stays in the runtime's `secrets`.

use sloppod_contracts::sealer::{SealingKeys, SecretField};
use sloppod_db::secrets::{self, SecretRequestRow};
use sloppod_session::handle::Call;
use uuid::Uuid;

use crate::{AppState, db};

/// Where the session's checkout of `repo` is: its own repository's, or one it cloned of another it can push to.
fn checkout_dir(session: &db::SessionRow, repo: &str) -> String {
    match &session.repo {
        Some(own) if sloppod_contracts::same_repo(own, repo) => crate::link::REPO_DIR.to_owned(),
        _ => format!("{}/{repo}", crate::link::REPOS_DIR),
    }
}

/// Asks the session's pod to write the sealed files it hasn't yet, through its agent wherever that's linked: here, or
/// at the replica that owns the session ([`Call::DeliverSealed`], ADR 38). Says whether a pod was there to ask; one
/// that links later is asked then, once its agent is up.
pub async fn deliver(state: &AppState, session: Uuid) -> bool {
    match state.hub.at_owner(session, || Call::DeliverSealed).await {
        Ok(Some(asked)) => asked.as_bool().unwrap_or(false),
        Ok(None) => deliver_here(state, session).await,
        Err(e) => {
            tracing::warn!(%session, error = %e, "asking the session's owner to deliver its sealed files");
            false
        }
    }
}

/// [`deliver`] through the agent linked here, if it is.
pub async fn deliver_here(state: &AppState, session: Uuid) -> bool {
    let Some(agent) = state.hub.agent(session).await else {
        return false;
    };
    let (row, pending) = match (
        db::get_session(&state.db, session).await,
        secrets::undelivered(&state.db, session).await,
    ) {
        (Ok(Some(row)), Ok(pending)) => (row, pending),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(%session, error = %e, "reading the sealed files a session's pod hasn't written");
            return true;
        }
        (Ok(None), _) => return true,
    };
    for request in pending {
        let Some(sealed) = request.sealed else {
            continue;
        };
        if !agent.write_file(
            request.id,
            checkout_dir(&row, &request.repo),
            request.path,
            sealed,
        ) {
            tracing::info!(%session, "the session's pod can't take sealed files yet; they wait");
            break;
        }
    }
    true
}

/// What the agent is told once its pod wrote (or couldn't write) a sealed file. It names what the file holds, never a
/// value.
pub fn written_notice(row: &SecretRequestRow) -> String {
    if let Some(error) = &row.delivery_error {
        return format!(
            "sloppod: the user sealed the secret you asked for (secret request {}), but it couldn't be written at {} in \
             your checkout of {}: {error}. The sealed file is kept: fix that (clone the repository there, say) and it's \
             written again as your turn ends, and you're told.",
            row.id, row.path, row.repo
        );
    }
    let fields: Vec<String> = serde_json::from_value::<Vec<SecretField>>(row.fields.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.name)
        .collect();
    let keys: Option<SealingKeys> = serde_json::from_value(row.keys.clone()).ok();
    let (count, source) = keys
        .map(|k| (k.keys.len(), k.source.description))
        .unwrap_or_default();
    format!(
        "sloppod: the user sealed the secret you asked for (secret request {}): {} in your checkout of {} is written, \
         uncommitted, {}sealed with {} to {count} key(s) from {source}, holding {}. Commit and push it like any other \
         change. Anything in it changed afterwards, its public parts too, makes a file nothing can decrypt: that's a \
         new request.",
        row.id,
        row.path,
        row.repo,
        if row.replaced == Some(true) {
            "replacing the file that was there, "
        } else {
            ""
        },
        row.sealer,
        fields.join(", "),
    )
}

/// The pod says it wrote a sealed file, or why it couldn't. Written, the stored copy goes and the agent is told. Not,
/// the copy stays for the next try (as a turn ends, or the pod links again), and the agent is told the first time only,
/// so a try that fails again as each turn ends doesn't make a turn of its own.
pub async fn written(
    state: &AppState,
    session: Uuid,
    id: Uuid,
    replaced: bool,
    error: Option<String>,
) {
    let outcome = match &error {
        None => secrets::written(&state.db, session, id, replaced)
            .await
            .map(|row| row.map(|row| (row, true))),
        Some(error) => secrets::write_failed(&state.db, session, id, error).await,
    };
    let (row, tell) = match outcome {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%session, request = %id, error = %e, "recording a sealed file written");
            return;
        }
    };
    state.hub.broadcast_secret_request(&row.to_api());
    if tell {
        state.hub.notify(session, written_notice(&row)).await;
    }
}
