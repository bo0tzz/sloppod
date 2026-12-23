//! Telling a turn that failed on the account's usage limit from other failures, and when a session whose accounts are
//! all limited tries again (#251). Carrying on with another account is the runtime's (`limits`).
//!
//! claude-agent-acp's `quota/status_update` isn't one of the signs: it is the account's snapshot, pushed whenever it
//! changes and apart from the session's updates, so a rejected window says neither that a turn stopped nor which
//! one, and an exhausted pool with extra usage left still runs turns.

use chrono::{DateTime, Duration, Utc};
use sloppod_accounts::quota::PROBE_AFTER;

use crate::agent::RpcError;

use sloppod_base::limit_text::CLAUDE_LIMIT_PREFIXES;
pub use sloppod_base::limit_text::is_limit_message;

/// After the reported reset, so the first request after it isn't refused by a clock a little behind.
const MARGIN: Duration = Duration::minutes(1);

/// ACP's error code for a request the account's quota refused.
const QUOTA_EXCEEDED: i64 = -32003;

/// Whether a turn failed because the account is at its usage limit, which resets by itself in time. Both adapters
/// fail the prompt with ACP's `QUOTA_EXCEEDED` code now: codex-acp since 2.14 without the `data.codexErrorInfo`
/// `usageLimitExceeded` it sent before (and for an API key's spend cap too, which also waits), claude-agent-acp
/// since 0.118 keeping its `data.errorKind` `rate_limit`. Before those, the data, or claude-agent-acp's text (e.g.
/// "You've hit your limit · resets 3pm") in the message.
pub fn is_usage_limit(error: &RpcError) -> bool {
    if error.code == QUOTA_EXCEEDED {
        return true;
    }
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

/// When the account's limit resets, as a usage-limit error says it: ACP's `QUOTA_EXCEEDED` carries `data.resetsAt`
/// (RFC 3339) when the adapter knows it.
pub fn reset_of(error: &RpcError) -> Option<DateTime<Utc>> {
    let resets_at = error.data.as_ref()?["resetsAt"].as_str()?;
    DateTime::parse_from_rfc3339(resets_at)
        .ok()
        .map(|reset| reset.with_timezone(&Utc))
}

fn is_limit_text(text: &str) -> bool {
    CLAUDE_LIMIT_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// Whether the agent whose `agent_state` this is says a usage limit only as text in a turn of its own:
/// claude-agent-acp, by the name it gives itself when it starts. Another adapter's text that reads the same is the
/// agent's, not a limit.
pub fn says_limits_as_text(agent_state: &serde_json::Value) -> bool {
    agent_state["agentInfo"]["name"]
        .as_str()
        .is_some_and(|name| name.rsplit('/').next() == Some("claude-agent-acp"))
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

/// What a failed turn's error says when the model's provider refused the account it was sent with, or sloppod had none
/// to send: a login that was signed out or revoked, a key that's wrong, a grant whose accounts were deleted. Trying the
/// turn again doesn't mend it; another account, or the owner signing in again, does.
const CREDENTIAL_FAILURES: &[&str] = &[
    "authentication required",
    "authentication_error",
    "401 unauthorized",
    "status 401",
    "invalid api key",
    "invalid x-api-key",
    "invalid_grant",
    "token_expired",
    "refresh token has expired",
    "refresh token was already used",
    "refresh token was revoked",
    "sign in again",
    "log in again",
    "chatgpt login was refused when refreshing it",
    "no chatgpt login configured",
    "has no codex access",
    "codex grant names was deleted",
];

/// Whether a failed turn's error is the provider refusing its account, or sloppod having none to send
/// ([`CREDENTIAL_FAILURES`]), rather than something passing that the turn might get past by trying again.
pub fn is_credential_failure(error: &str) -> bool {
    let error = error.to_lowercase();
    CREDENTIAL_FAILURES.iter().any(|said| error.contains(said))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn tells_a_refused_account_from_a_passing_failure() {
        for refused in [
            // What codex-acp said for every review turn once the owner's ChatGPT login was signed out (Dec 2026).
            "Internal error: Authentication required",
            "unexpected status 401 Unauthorized: {\"detail\":\"Could not parse your authentication token\"}",
            "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
            "unexpected status 503 Service Unavailable: sloppod: the chatgpt.com policy failed: the ChatGPT login was refused when refreshing it (400 Bad Request); sign in again with `codex login` and replace the credential",
            "unexpected status 403 Forbidden: sloppod: dev has no ChatGPT login configured; add one in sloppod's settings.",
            "sloppod: the ChatGPT login this session's codex grant names was deleted; the user can switch the grant to another login in the session's grants list.",
            "API Error: 401 {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"invalid x-api-key\"}}",
        ] {
            assert!(is_credential_failure(refused), "{refused}");
        }
        for passing in [
            "Internal error: API Error: 529 Overloaded",
            "unexpected status 503 Service Unavailable",
            "stream disconnected before completion: error sending request",
            "exceeded retry limit, last status: 500 Internal Server Error",
            "Internal error: You've hit your limit · resets 3pm (UTC)",
            // The token endpoint failing for a while leaves the login good.
            "unexpected status 503 Service Unavailable: sloppod: the chatgpt.com policy failed: refreshing the ChatGPT login failed (503 Service Unavailable); try again later",
            "unexpected status 503 Service Unavailable: sloppod: the chatgpt.com policy failed: refreshing the ChatGPT login failed (429 Too Many Requests); try again later",
        ] {
            assert!(!is_credential_failure(passing), "{passing}");
        }
    }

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
        // codex-acp 2.16's, whose data names only the quota pool.
        assert!(is_usage_limit(&RpcError {
            code: -32003,
            message: "Usage limits were exceeded".into(),
            data: Some(json!({"poolId": "codex"})),
        }));
        assert!(!is_usage_limit(&error(
            "Internal error: API Error: 529 Overloaded",
            Some(json!({"errorKind": "overloaded"}))
        )));
        assert!(!is_usage_limit(&error("upstream 503", None)));
    }

    #[test]
    fn reads_the_reset_a_quota_error_names() {
        // claude-agent-acp 0.118's.
        let quota = RpcError {
            code: -32003,
            message: "Quota exceeded".into(),
            data: Some(json!({
                "poolId": "session",
                "resetsAt": "2026-12-23T15:00:00.000Z",
                "errorKind": "rate_limit",
            })),
        };
        assert_eq!(
            reset_of(&quota),
            Some("2026-12-23T15:00:00Z".parse().unwrap())
        );
        for data in [
            None,
            Some(json!({"poolId": "codex"})),
            Some(json!({"resetsAt": "3pm"})),
            Some(json!({"resetsAt": 1797588000})),
        ] {
            assert_eq!(
                reset_of(&error("Quota exceeded", data.clone())),
                None,
                "{data:?}"
            );
        }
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
