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

/// The limits Claude Code names in its usage-limit message (its `rateLimitType`s' labels, and the session limit).
const CLAUDE_LIMITS: [&str; 9] = [
    "limit",
    "session limit",
    "5-hour limit",
    "weekly limit",
    "Opus limit",
    "Sonnet limit",
    "Fable limit",
    "usage credit limit",
    "fast limit",
];

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Whether a message the agent sent whole, outside a turn the hub sent, is Claude Code's message that the account is
/// at its usage limit: a turn Claude Code starts on its own, taking in a background task's end, has no prompt to
/// fail, so the limit comes only as this text. claude-agent-acp tells it apart by the same text; its structured
/// failure goes only to clients of JetBrains' AIR extension. Without a failed prompt to go by, the message is taken
/// field by field as Claude Code writes it, so the agent's own prose starting the same way isn't taken for it:
/// "You've hit your <limit> · resets <when> (<timezone>)", with anything after it set off by another " · ".
pub fn is_limit_message(text: &str) -> bool {
    let text = text.trim();
    let Some(rest) = CLAUDE_LIMIT_PREFIXES
        .iter()
        .find_map(|p| text.strip_prefix(p))
    else {
        return false;
    };
    let Some((what, reset)) = rest
        .strip_prefix(' ')
        .and_then(|rest| rest.split_once(" · resets "))
    else {
        return false;
    };
    let reset = reset.split(" · ").next().unwrap_or_default();
    !text.contains('\n') && CLAUDE_LIMITS.contains(&what) && is_reset_time(reset)
}

/// Whether the agent whose `agent_state` this is says a usage limit only as text in a turn of its own:
/// claude-agent-acp, by the name it gives itself when it starts. Another adapter's text that reads the same is the
/// agent's, not a limit.
pub fn says_limits_as_text(agent_state: &serde_json::Value) -> bool {
    agent_state["agentInfo"]["name"]
        .as_str()
        .is_some_and(|name| name.rsplit('/').next() == Some("claude-agent-acp"))
}

/// Whether `reset` is when Claude Code says a limit resets: a clock time, after a date when it's more than a day
/// off, then the timezone in brackets ("7:30pm (Europe/Amsterdam)", "Dec 12, 9am (UTC)", "Jan 3, 2027, 9am (UTC)").
fn is_reset_time(reset: &str) -> bool {
    let Some((when, zone)) = reset.strip_suffix(')').and_then(|r| r.rsplit_once(" (")) else {
        return false;
    };
    let digits = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
    };
    let clock = |s: &str| {
        let Some(s) = s.strip_suffix("am").or_else(|| s.strip_suffix("pm")) else {
            return false;
        };
        let (hour, minute) = s.split_once(':').unwrap_or((s, "00"));
        digits(hour, 2)
            && hour.parse::<u8>().is_ok_and(|h| (1..=12).contains(&h))
            && minute.len() == 2
            && digits(minute, 2)
    };
    let month_day = |s: &str| {
        s.split_once(' ')
            .is_some_and(|(month, day)| MONTHS.contains(&month) && digits(day, 2))
    };
    let date = |fields: &[&str]| match fields {
        [] => true,
        [day] => month_day(day),
        [day, year] => month_day(day) && year.len() == 4 && digits(year, 4),
        _ => false,
    };
    let fields: Vec<&str> = when.split(", ").collect();
    let Some((time, date_fields)) = fields.split_last() else {
        return false;
    };
    !zone.is_empty() && !zone.contains(char::is_whitespace) && clock(time) && date(date_fields)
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
            "You've hit your weekly limit · resets Dec 12, 9am (UTC)",
            "You've reached your Fable limit · resets Jan 3, 2027, 9am (UTC)",
            "You've hit your 5-hour limit · resets 7:30pm (Europe/Amsterdam) · progress saved",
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
            "You've hit your retry limit · resets every day at 3pm (UTC)",
            "You've hit your 5-hour limit · resets every day at 3pm (UTC)",
            "You've hit your 5-hour limit · resets 13pm (UTC)",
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
