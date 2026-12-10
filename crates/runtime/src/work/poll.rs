//! What items follow that the runtime has to look at itself (ADR 30): the issues and pull requests links point at,
//! read as GitHub's deliveries tell of them and polled as `webhooks` has it, every minute for a repository that sends
//! none and only as a backstop for one that does. Sessions and proposals are followed as they move
//! (`follow::sessions_moving`, `follow::proposal_moved`); a slow pass over all of them, from the start, makes up what
//! was missed.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::AppState;
use crate::work::follow;

/// How often linked issues and pull requests are looked at, for those of a repository that sends no deliveries.
const POLL: Duration = Duration::from_secs(60);
/// How often every link to a session or a proposal is followed, besides as they move.
const RECONCILE: Duration = Duration::from_secs(15 * 60);

pub async fn run(state: AppState) {
    let db = state.db.clone();
    tokio::spawn(async move {
        let listener = loop {
            match follow::listen(&db).await {
                Ok(listener) => break listener,
                Err(e) => {
                    tracing::warn!(error = %e, "listening for sessions moving");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        };
        follow::sessions_moving(db, listener).await;
    });
    tokio::spawn(highlights(state.clone()));
    let mut every = tokio::time::interval(POLL);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut deliveries = state.github_events.listen();
    let mut reconciled: Option<Instant> = None;
    let mut polled: HashMap<(String, String, u64), Instant> = HashMap::new();
    loop {
        let hints = tokio::select! {
            _ = every.tick() => None,
            first = deliveries.first() => Some(deliveries.gather(first).await),
        };
        if hints.is_none() && reconciled.is_none_or(|at| at.elapsed() >= RECONCILE) {
            follow::reconcile(&state.db).await;
            reconciled = Some(Instant::now());
        }
        let mut seen = HashSet::new();
        let due = |owner: &str, repo: &str, number: u64| {
            let key = (owner.to_owned(), repo.to_ascii_lowercase(), number);
            let due = state.github_events.due(
                hints.as_ref(),
                repo,
                Some(number),
                polled.get(&key).copied(),
                POLL,
            );
            if due {
                polled.insert(key.clone(), Instant::now());
            }
            seen.insert(key);
            due
        };
        if let Err(e) = follow::issues(&state.db, &state.credentials, due).await {
            tracing::warn!(error = ?e, "following linked issues");
        }
        // Links that are no longer open aren't looked at again.
        polled.retain(|key, _| seen.contains(key));
    }
}

/// Shows the owner's UIs the highlights the rules make as they change items (`HIGHLIGHTED`), once those changes commit.
/// One made while the listener was away is still in the session's list, read the next time it's loaded.
async fn highlights(state: AppState) {
    let mut listener = loop {
        match follow::listen_to(&state.db, crate::work::HIGHLIGHTED).await {
            Ok(listener) => break listener,
            Err(e) => {
                tracing::warn!(error = %e, "listening for the work graph's highlights");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    };
    loop {
        let id = match listener.try_recv().await {
            Ok(Some(notice)) => match notice.payload().parse::<uuid::Uuid>() {
                Ok(id) => id,
                Err(_) => continue,
            },
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(error = ?e, "listening for the work graph's highlights");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        match crate::db::highlight(&state.db, id).await {
            Ok(Some(row)) => state.hub.broadcast_highlight(&row.to_api()),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "reading a highlight of the work graph's"),
        }
    }
}
