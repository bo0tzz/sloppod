//! What items follow that the runtime has to look at itself (ADR 30): the issues and pull requests links point at,
//! read as GitHub's deliveries tell of them and polled as `webhooks` has it, every minute for a repository that sends
//! none and only as a backstop for one that does. Sessions and proposals are followed as they move
//! (`follow::sessions_moving`, `follow::proposal_moved`); a slow pass over all of them, from the start, makes up what
//! was missed. And a sweep files open issues no item links into their graph's Inbox (#611), as often as the issues are
//! polled: its listing of a repository's open issues stands in for reading each of them, so a repository with many
//! linked issues costs a listing a minute, not a read of each; only those it no longer lists open are read.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::AppState;
use crate::webhooks::About;
use crate::work::{follow, issues};
use sloppod_state::webhooks::Hints;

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
    let mut every = tokio::time::interval(POLL);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut deliveries = state.github_events.listen();
    let mut reconciled: Option<Instant> = None;
    let mut polled: HashMap<(String, String, u64), Instant> = HashMap::new();
    let mut swept: HashMap<(String, String), Instant> = HashMap::new();
    // The open issues each sweep listed, by owner and repository, and when.
    let mut listed: HashMap<(String, String), (Instant, HashSet<u64>)> = HashMap::new();
    loop {
        let hints = tokio::select! {
            _ = every.tick() => None,
            first = deliveries.first() => Some(deliveries.gather(first).await),
        };
        // One replica reads GitHub for all of them (ADR 38); every one hears the deliveries, so the holder acts on them.
        if sloppod_db::jobs::Lease::take(&state.db, state.replica, sloppod_db::jobs::Job::WorkPoll)
            .await
            .is_none()
        {
            continue;
        }
        if hints.is_none() && reconciled.is_none_or(|at| at.elapsed() >= RECONCILE) {
            follow::reconcile(&state.db).await;
            reconciled = Some(Instant::now());
        }
        let sweep_due = |owner: &str, repo: &str| {
            let key = (owner.to_owned(), repo.to_ascii_lowercase());
            let due = match &hints {
                Some(Hints::Everything) => true,
                Some(Hints::Events(events)) => events
                    .iter()
                    .any(|event| event.on(repo) && matches!(event.about, About::Issue(_))),
                None => state
                    .github_events
                    .due(None, repo, None, swept.get(&key).copied(), POLL),
            };
            if due {
                swept.insert(key, Instant::now());
            }
            due
        };
        let skip = &state.config.work_skip_labels;
        match issues::sweep(&state.db, &state.credentials, skip, sweep_due).await {
            Ok(done) => {
                for (owner, repo, open) in done.open {
                    listed.insert((owner, repo), (Instant::now(), open));
                }
            }
            Err(e) => tracing::warn!(error = ?e, "sweeping for issues no item links"),
        }
        let mut seen = HashSet::new();
        let due = |owner: &str, repo: &str, number: u64| {
            let key = (owner.to_owned(), repo.to_ascii_lowercase(), number);
            // An issue the last sweep listed open, while that's as fresh as a poll would be, needs no read of its own.
            let fresh = listed
                .get(&(key.0.clone(), key.1.clone()))
                .is_some_and(|(at, open)| {
                    open.contains(&number)
                        && at.elapsed() + POLL / 2 < state.github_events.every(repo, POLL)
                        && polled.get(&key).is_none_or(|last| last < at)
                });
            if hints.is_none() && fresh {
                polled.insert(key.clone(), Instant::now());
                seen.insert(key);
                return false;
            }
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
