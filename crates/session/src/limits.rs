//! Telling a turn that failed on the account's usage limit from other failures, and when a session whose accounts are
//! all limited tries again (#251). Carrying on with another account is the runtime's (`limits`).

use chrono::{DateTime, Duration, Utc};
use sloppod_accounts::quota::PROBE_AFTER;

use crate::agent::RpcError;

/// After the reported reset, so the first request after it isn't refused by a clock a little behind.
const MARGIN: Duration = Duration::minutes(1);

/// How claude-agent-acp's synthetic usage-limit messages start (the Claude Agent SDK's
/// `USAGE_LIMIT_ERROR_PREFIXES`) that reset in time, for when the failed prompt's error carries no kind.
const CLAUDE_LIMIT_PREFIXES: [&str; 2] = ["You've hit your", "You've reached your"];

/// Whether a turn failed because the account is at its usage limit, which resets by itself in time: claude-agent-acp
/// fails the prompt with `data.errorKind` `rate_limit` (its text, e.g. "You've hit your limit · resets 3pm", in the
/// message), codex-acp with `data.codexErrorInfo` `usageLimitExceeded`.
pub fn is_usage_limit(error: &RpcError) -> bool {
    let data = error.data.as_ref();
    let kind = |key: &str| data.and_then(|d| d[key].as_str());
    if kind("errorKind") == Some("rate_limit")
        || kind("codexErrorInfo") == Some("usageLimitExceeded")
    {
        return true;
    }
    is_limit_text(
        error
            .message
            .strip_prefix("Internal error: ")
            .unwrap_or(&error.message),
    )
}

fn is_limit_text(text: &str) -> bool {
    CLAUDE_LIMIT_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// Whether a message the agent sent whole, outside a turn the hub sent, is claude-agent-acp's message that the
/// account is at its usage limit: a turn Claude Code starts on its own, taking in a background task's end, has no
/// prompt to fail, so the limit comes only as this text. Without a failed prompt to go by, it takes the message's
/// whole shape, one line naming a limit and when it resets ("You've hit your 5-hour limit · resets 7:30pm
/// (Europe/Amsterdam)"), so the agent's own prose starting the same way isn't taken for it.
pub fn is_limit_message(text: &str) -> bool {
    let text = text.trim();
    let Some(rest) = CLAUDE_LIMIT_PREFIXES
        .iter()
        .find_map(|p| text.strip_prefix(p))
    else {
        return false;
    };
    let Some((what, reset)) = rest.split_once(" · resets ") else {
        return false;
    };
    !text.contains('\n')
        && text.len() <= 160
        && what.ends_with("limit")
        && what.split_whitespace().count() <= 3
        && is_reset_time(reset)
}

/// Whether `reset` is when Claude Code says a limit resets: a time of day, maybe after a date, then the user's
/// timezone in brackets ("7:30pm (Europe/Amsterdam)", "Dec 12, 9am (UTC)").
fn is_reset_time(reset: &str) -> bool {
    let Some((when, zone)) = reset
        .trim_end()
        .strip_suffix(')')
        .and_then(|r| r.rsplit_once(" ("))
    else {
        return false;
    };
    let time = |word: &str| {
        word.strip_suffix("am")
            .or_else(|| word.strip_suffix("pm"))
            .is_some_and(|clock| {
                !clock.is_empty() && clock.chars().all(|c| c.is_ascii_digit() || c == ':')
            })
    };
    !zone.is_empty()
        && !zone.contains(char::is_whitespace)
        && when.split_whitespace().last().is_some_and(time)
        && when.split_whitespace().count() <= 4
}

/// When a session that just hit its limit tries again: just after `reset`, when the account's limit is known to
/// reset then, otherwise after a while.
pub fn wait_until(reset: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    reset
        .filter(|reset| *reset > now)
        .map_or(now + PROBE_AFTER, |reset| reset + MARGIN)
}

/// What a session whose turn hit its usage limit does next.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// Another account on its grant isn't at its limit: the session carries on at once with it, told this (#252).
    Fallback(String),
    /// Every account on its grant is: it waits for the earliest reset, if one is known (#251).
    Wait(Option<DateTime<Utc>>),
    /// It isn't a limit the runtime knows the accounts of: an endpoint's model (#461), whose errors (a budget spent, a
    /// rate limit) are the endpoint's to explain. The turn counts as failed, with this error.
    Failed(String),
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn error(message: &str, data: Option<Value>) -> RpcError {
        RpcError {
            code: -32603,
            message: message.into(),
            data,
        }
    }

    #[test]
    fn tells_usage_limits_from_other_failures() {
        assert!(is_usage_limit(&error(
            "Internal error: You've hit your limit · resets 3pm (UTC)",
            Some(json!({"errorKind": "rate_limit"}))
        )));
        assert!(is_usage_limit(&error(
            "Internal error: You've hit your session limit · resets 3pm (UTC)",
            None
        )));
        assert!(is_usage_limit(&error(
            "Internal error",
            Some(
                json!({"message": "You've hit your usage limit.", "codexErrorInfo": "usageLimitExceeded"})
            )
        )));
        assert!(!is_usage_limit(&error(
            "Internal error: API Error: 529 Overloaded",
            Some(json!({"errorKind": "overloaded"}))
        )));
        assert!(!is_usage_limit(&error("upstream 503", None)));
    }

    #[test]
    fn tells_the_limit_message_from_prose_that_starts_like_it() {
        for message in [
            "You've hit your 5-hour limit · resets 7:30pm (Europe/Amsterdam)",
            "You've hit your session limit · resets 5pm (Europe/Amsterdam)",
            "You've hit your limit · resets 3pm (UTC)",
            "You've reached your weekly limit · resets Dec 12, 9am (UTC)",
        ] {
            assert!(is_limit_message(message), "{message}");
        }
        for prose in [
            "You've reached your requested coverage target.",
            "You've hit your limit of retries, so I stopped the loop.",
            "You've hit your rate limit in the test fixture · resets 3pm in the mock, which the next run checks.",
            "You've hit your limit · resets 3pm (UTC)\nSo I'll wait.",
            "You've hit your retry limit · resets when you restart the worker",
            "You've hit your retry limit · resets at 3pm (when the worker restarts)",
            "The tests passed. You've hit your 5-hour limit · resets 7:30pm",
        ] {
            assert!(!is_limit_message(prose), "{prose}");
        }
    }

    #[test]
    fn waits_for_a_known_reset_or_tries_again_later() {
        let now = Utc::now();
        assert_eq!(wait_until(None, now), now + PROBE_AFTER);
        let reset = now + Duration::hours(2);
        assert_eq!(wait_until(Some(reset), now), reset + MARGIN);
        // A reset that's passed doesn't hold the session up.
        let later = now + Duration::hours(3);
        assert_eq!(wait_until(Some(reset), later), later + PROBE_AFTER);
    }
}
