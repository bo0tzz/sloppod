//! Snoozed highlights coming back (#467): the user puts one off until later, and the runtime brings it back when its
//! time passes, so it counts as waiting on them again.

use std::time::Duration;

use crate::{AppState, db};

/// How often a snooze is checked for having run out: about when it's due, rather than at the minute.
const EVERY: Duration = Duration::from_secs(60);

pub async fn run(state: AppState) {
    let mut every = tokio::time::interval(EVERY);
    loop {
        every.tick().await;
        wake_due(&state).await;
    }
}

/// Brings back the highlights whose snooze has run out, telling the session each is in and the owner's connections:
/// it's in the user's "for you" list again and counts as waiting on them. No turn starts and the agent isn't told, as
/// when it was snoozed.
async fn wake_due(state: &AppState) {
    let due = match db::due_highlights(&state.db).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "listing highlights whose snooze has run out");
            return;
        }
    };
    for row in due {
        // Tells the session's UIs the highlight as it is now, and its owner's connections that what waits changed.
        state.hub.broadcast_highlight(&row.to_api());
    }
}

/// Writes a highlight the user saw, or the agent took back, as a span from when it was made (#487).
pub fn trace_closed(state: &AppState, row: &db::HighlightRow) {
    let (end, at) = match (row.seen_at, row.retracted_at) {
        (Some(at), _) => ("seen", at),
        (None, Some(at)) => ("retracted", at),
        (None, None) => return,
    };
    let span = crate::traces::Written::new("sloppod.highlight", row.created_at, at)
        .attribute("sloppod.highlight.id", row.id.to_string())
        .attribute("sloppod.highlight.end", end);
    state.traces.finished_about(row.session_id, span);
}
