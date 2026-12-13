//! Work that's only in a session's workspace (ADR 25): its supervisor reports each checkout's changes not committed
//! and commits on no remote. The runtime keeps the latest report, which archiving checks, and when a turn ends with
//! such work it nudges the agent to push it while the turn's prompt cache is still warm.

use sloppod_protocol::api::SessionKind;
use sloppod_protocol::link::Checkout;
use uuid::Uuid;

use crate::{AppState, db};

/// A turn ended: asks the session's supervisor how its checkouts stand, so the answer can nudge the agent to push.
/// Whether the session is a work session, whose sealed files the pod couldn't write before are tried again.
pub async fn turn_ended(state: &AppState, id: Uuid) -> bool {
    let Ok(Some(session)) = db::get_session(&state.db, id).await else {
        return false;
    };
    if session.kind != SessionKind::Work {
        return false;
    }
    if let Some(agent) = state.hub.agent(id).await {
        agent.report_checkouts();
    }
    true
}

/// A report of a session's checkouts, as its supervisor sent it.
pub struct Report {
    pub checkouts: Vec<Checkout>,
    /// The runtime asked for it as a turn ended.
    pub requested: bool,
    /// Every checkout could be read.
    pub complete: bool,
    /// When the supervisor started taking it, in milliseconds since the epoch; 0 for now.
    pub taken_at: u64,
    /// Taken as the pod stopped, once its agent had.
    pub last: bool,
}

/// A report from the session's supervisor: kept unless one taken later is, and, when the runtime asked for it as a
/// turn ended, the agent nudged to push the work in it.
pub async fn on_report(state: &AppState, id: Uuid, report: Report) {
    let Ok(Some(session)) = db::get_session(&state.db, id).await else {
        return;
    };
    let taken_at = chrono::DateTime::from_timestamp_millis(report.taken_at as i64)
        .filter(|_| report.taken_at > 0)
        .unwrap_or_else(chrono::Utc::now);
    match db::set_checkouts(
        &state.db,
        id,
        &report.checkouts,
        report.complete,
        report.last,
        taken_at,
    )
    .await
    {
        Ok(true) => {}
        // A report taken later is kept already, and says more about now than this one.
        Ok(false) => return,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "keeping the state of the session's checkouts");
            return;
        }
    }
    let unpushed: Vec<Checkout> = report
        .checkouts
        .into_iter()
        .filter(Checkout::has_unpushed_work)
        .collect();
    if session.unpushed_work().as_ref() != Some(&unpushed)
        || session.checkouts_complete != report.complete
    {
        state.hub.broadcast_session(id).await;
    }
    if report.requested
        && !unpushed.is_empty()
        && session.kind == SessionKind::Work
        && session.deleted_at.is_none()
    {
        nudge(state, id, &unpushed).await;
    }
}

/// Tells the agent to push its work, once for each state of it: a session that means to keep its changes local is
/// asked again only once they change (a new commit, say), not at every turn's end.
async fn nudge(state: &AppState, id: Uuid, unpushed: &[Checkout]) {
    let (turns_ended, running) = state.hub.turn_state(id).await;
    if running {
        return;
    }
    let nudged = fingerprint(unpushed);
    let before = match db::claim_checkouts_nudge(&state.db, id, &nudged).await {
        Ok(Some(before)) => before,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "noting a nudge to push");
            return;
        }
    };
    let sent = state
        .hub
        .notify_when_idle(id, Some(turns_ended), nudge_text(unpushed))
        .await;
    if sent {
        tracing::info!(session = %id, checkouts = unpushed.len(), "nudged a session to push its work");
    } else if let Err(e) =
        db::unclaim_checkouts_nudge(&state.db, id, &nudged, before.as_deref()).await
    {
        tracing::warn!(session = %id, error = %e, "taking back a nudge to push that wasn't sent");
    }
}

/// What a nudge is for: each checkout with work, at its commit, and what's unpushed there. Uncommitted changes count
/// as one state however they change, so editing on without committing isn't nudged again.
fn fingerprint(unpushed: &[Checkout]) -> String {
    unpushed
        .iter()
        .map(|c| {
            format!(
                "{}@{}:{}:{}:{}:{}",
                c.path,
                c.head.as_deref().unwrap_or("-"),
                c.uncommitted,
                c.unpushed,
                c.branches.join("|"),
                c.stashes
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The nudge a session gets for work only in its workspace (`unpushed`), which the evals render too.
pub fn nudge_text(unpushed: &[Checkout]) -> String {
    let what: Vec<String> = unpushed
        .iter()
        .map(|c| {
            let mut parts = Vec::new();
            if c.uncommitted {
                parts.push("changes not committed".to_owned());
            }
            match c.unpushed {
                0 => {}
                1 => parts.push("a commit on no remote".to_owned()),
                n => parts.push(format!("{n} commits on no remote")),
            }
            if !c.branches.is_empty() {
                let names: Vec<String> = c.branches.iter().map(|b| format!("`{b}`")).collect();
                let word = if names.len() == 1 {
                    "branch"
                } else {
                    "branches"
                };
                parts.push(format!(
                    "{word} {} not checked out, with commits on no remote",
                    names.join(", ")
                ));
            }
            match c.stashes {
                0 => {}
                1 => parts.push("a stash entry".to_owned()),
                n => parts.push(format!("{n} stash entries")),
            }
            format!("`{}` ({})", c.path, parts.join(", "))
        })
        .collect();
    format!(
        "sloppod: your turn ended with work only in this workspace: {}. An idle session is parked, and in time \
         archived, which deletes its workspace; what's pushed stays. Push what's worth keeping, to your session branch \
         or one granted to you. If none is, carry on: this isn't raised again.",
        what.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(path: &str, head: &str, uncommitted: bool, unpushed: u32) -> Checkout {
        Checkout {
            path: path.to_owned(),
            head: Some(head.to_owned()),
            uncommitted,
            unpushed,
            branches: Vec::new(),
            stashes: 0,
        }
    }

    #[test]
    fn editing_on_without_committing_is_the_same_state_but_a_new_commit_is_not() {
        let dirty = fingerprint(&[checkout("repo", "abc", true, 0)]);
        assert_eq!(dirty, fingerprint(&[checkout("repo", "abc", true, 0)]));
        assert_ne!(dirty, fingerprint(&[checkout("repo", "def", true, 1)]));
        assert_ne!(dirty, fingerprint(&[checkout("repo", "abc", false, 1)]));
        let stashed = Checkout {
            stashes: 1,
            ..checkout("repo", "abc", true, 0)
        };
        assert_ne!(dirty, fingerprint(std::slice::from_ref(&stashed)));
        let branched = Checkout {
            branches: vec!["side".to_owned()],
            ..stashed.clone()
        };
        assert_ne!(fingerprint(&[stashed]), fingerprint(&[branched]));
    }

    #[test]
    fn the_nudge_names_branches_not_checked_out_and_stashes() {
        let text = nudge_text(&[Checkout {
            branches: vec!["a".to_owned(), "b".to_owned()],
            stashes: 2,
            ..checkout("repo", "abc", false, 0)
        }]);
        assert!(text.contains(
            "`repo` (branches `a`, `b` not checked out, with commits on no remote, 2 stash entries)"
        ), "{text}");
    }

    #[test]
    fn the_nudge_says_what_is_where() {
        let text = nudge_text(&[
            checkout("repo", "abc", true, 2),
            checkout("wt/x", "def", false, 1),
        ]);
        assert!(text.contains(
            "`repo` (changes not committed, 2 commits on no remote); `wt/x` (a commit on no remote)"
        ));
    }
}
