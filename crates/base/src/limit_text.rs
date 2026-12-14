//! Claude Code's message that the account is at its usage limit, told from other text: the session hub goes by it when
//! a turn Claude Code starts on its own hits the limit, and semantic search leaves it out, since it says nothing of
//! the work (#251).

/// How claude-agent-acp's synthetic usage-limit messages start (the Claude Agent SDK's
/// `USAGE_LIMIT_ERROR_PREFIXES`) that reset in time, for when the failed prompt's error carries no kind.
pub const CLAUDE_LIMIT_PREFIXES: [&str; 2] = ["You've hit your", "You've reached your"];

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
