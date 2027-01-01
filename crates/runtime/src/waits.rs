//! Sessions wait for a time, a GitHub event, a pull request's checks ([`pull`]), a check or a deploy (#72, ADR 5). The
//! agent sets a wait with `wait_for`: a reason, a timer and, optionally, webhook events, each with a CEL filter on its
//! payload, a pull request whose checks it waits on, a check ([`check`]), a wasm module of its own the runtime runs on a
//! schedule, and a commit of sloppod's that the runtime's build has to have. Its conditions are alternatives: the first
//! to fire ends the wait, and the session is told as news it has to act on, which wakes it if it's parked. A session
//! with an open wait parks once it's quiet for a minute, unless the user woke it or wrote to it since; it doesn't settle,
//! and isn't archived by time. Waits end only when they fire or are cleared (`stop_waiting`, the user, archiving): news,
//! messages and waking clear nothing. Every wait has a timer, since webhooks get missed.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sloppod_contracts::forge::{RepoName, is_hosted};
use sloppod_contracts::{SessionRole, same_repo};
use sloppod_db::claims;
use sloppod_db::notices::Receipt;
use sloppod_db::waits::{self, WaitRow};
use sloppod_protocol::api::WaitEvent;
use sqlx::PgPool;
use uuid::Uuid;

use crate::api::{ApiError, ApiResult, not_found};
use crate::github::GitHubApp;
use crate::session::Hub;
use crate::users::User;
use crate::webhooks::Delivery;
use crate::{AppState, db, lifecycle};
use sloppod_base::api_error::failure_message;

pub mod check;
pub mod pull;

pub const WAIT_FOR: &str = "wait_for";
pub const STOP_WAITING: &str = "stop_waiting";
pub const LIST_WAITS: &str = "list_waits";

/// How long a wait's reason may be, in characters: it's shown to the user.
const REASON_LIMIT: usize = 300;
/// How many events one wait may listen for.
const EVENTS_LIMIT: usize = 10;
/// How long a filter may be, in characters.
const FILTER_LIMIT: usize = 1000;
/// How long a filter may take on one delivery: CEL always ends, but a payload can be large.
const FILTER_TIME: Duration = Duration::from_millis(100);
/// How much of a delivery's payload the session is told, in characters.
const PAYLOAD_LIMIT: usize = 4000;
/// How much of each text in it, in characters.
const TEXT_LIMIT: usize = 500;
/// How often timers are checked, unless the deployment sets it (`wait_tick`): about when they run out, rather than at
/// the minute.
const EVERY: Duration = Duration::from_secs(60);

/// Work that ends waits and tells their sessions (ADR 38): claimed work, which the replica's claims wait for as it
/// drains, that also holds off the hub's drain ([`Hub::hold_off_drain`]), so a session it tells that no replica owns (one parked,
/// say) can still be claimed to queue the notice. `None` once the replica starts to stop: it ends no more waits, and
/// another replica's loops end them.
pub(crate) struct Ending {
    _hold: crate::session::DrainHold,
    _working: claims::Working,
}

pub(crate) fn ending(hub: &Hub, replica: Uuid) -> Option<Ending> {
    let hold = hub.hold_off_drain()?;
    let working = claims::working(replica)?;
    Some(Ending {
        _hold: hold,
        _working: working,
    })
}

/// Whether a session has the wait tools: work sessions and sub-sessions, not reviewers.
pub fn offered(role: &SessionRole) -> bool {
    matches!(role, SessionRole::Work | SessionRole::SubSession { .. })
}

pub fn tools(role: &SessionRole) -> Vec<Value> {
    if !offered(role) {
        return Vec::new();
    }
    vec![
        json!({
            "name": WAIT_FOR,
            "description": "Wait for something outside this session: a time, a GitHub event on a repository, a pull request's checks finishing, what a check of yours finds, or a deploy of sloppod. Once you've set a wait and gone quiet for a minute (nothing queued, no permission request open, none of your commands running), the session parks; an open question or a pending proposal doesn't hold it up, since their outcomes wake it anyway. The first of the wait's conditions to fire ends the wait and wakes the session with a notice naming the wait and what fired, for you to act on. A wait is one-shot: once it has fired it's over, so set a new one if you still need to wait. Every wait has a timer, since webhooks get missed: `until`, or the deployment's default (a week, unless it's set otherwise) without it; the reply says when it runs out. When the timer fires first, check for yourself whether what you waited for happened. You can hold several waits at once. News, messages and the user waking the session don't end a wait; only its firing, `stop_waiting`, the user ending it or archiving the session do. While a wait is open the session doesn't settle, so `stop_waiting` what you no longer need before `finish_session`. Say what you wait for in your status (`set_status`) before you go quiet.\n\nEvents come from the owner's GitHub App's webhook: only events the App subscribes to, on repositories it's installed on and this session holds a grant for. For anything else, such as an upstream project's releases on a repository without the App, use a `check`. `filter` is a CEL expression on the delivery's `payload` (and `event`, its name) that has to be true for the event to count; a field the payload lacks makes it false, so guard optional ones with `has()`. Examples:\n- a pull request in another repository merged: {\"event\": \"pull_request\", \"repo\": \"o/other\", \"filter\": \"payload.action == 'closed' && payload.pull_request.number == 42 && payload.pull_request.merged\"}\n- Renovate opened a pull request: {\"event\": \"pull_request\", \"repo\": \"o/r\", \"filter\": \"payload.action == 'opened' && payload.sender.login == 'renovate[bot]'\"}\n- the deploy workflow on main finished: {\"event\": \"workflow_run\", \"repo\": \"o/r\", \"filter\": \"payload.action == 'completed' && payload.workflow_run.name == 'deploy' && payload.workflow_run.head_branch == 'main'\"}\n- issue 7 got a comment or closed, as two events of one wait: {\"event\": \"issue_comment\", \"repo\": \"o/r\", \"filter\": \"payload.action == 'created' && payload.issue.number == 7\"} and {\"event\": \"issues\", \"repo\": \"o/r\", \"filter\": \"payload.action == 'closed' && payload.issue.number == 7\"}\n- a release of one of the owner's repositories: {\"event\": \"release\", \"repo\": \"o/lib\", \"filter\": \"payload.action == 'published'\"}\n\n`pull` waits on a pull request's checks (any in a repository you hold, Renovate's too): it fires once every check on its head has finished (`checks: \"done\"`, the default; all passing must still hold 2 minutes later, as workflows add checks as they start), or, with `\"failed\"`, at the first failure even while others run, with the head commit and each check's outcome, and follows a push to the head. Use it rather than polling `gh pr checks`; a result already in (with `\"done\"`, all finished and one failed; with `\"failed\"`, any failure) is answered at once, with no wait set.\n\n`check` is for what sends no webhook (an upstream release, a package version, an endpoint coming up): a WebAssembly module of yours that the runtime runs every `every` (at least 15m), without a model. It's read from your workspace and run once as the wait is set, and the reply says how that went. The module exports `check`, which gets `config` as its JSON input and outputs JSON {\"wake\": bool, \"note\"?: string}: a run that says wake fires the wait with its note, and 3 failed runs in a row end it with the error. Build it with an Extism PDK: JS (`mise use -g github:extism/js-pdk aqua:WebAssembly/binaryen`, then `extism-js check.js -i check.d.ts -o check.wasm`, check.d.ts being `declare module \"main\" { export function check(): I32; }`) or Rust (`extism-pdk`, `--target wasm32-unknown-unknown`). Its HTTP (the PDK's `Http.request` or `http::request`) goes through this session's egress like yours, credentials included, but https only, to public addresses, following no redirects; no files, environment, sockets or sleep. A run gets about 10s, 64 MiB and 10 requests of up to 1 MiB. Example, a new release of o/r, with config {\"repo\": \"o/r\", \"current\": \"v1.2.0\"}:\n```js\nfunction check() {\n  const { repo, current } = JSON.parse(Host.inputString());\n  const r = Http.request({ url: `https://api.github.com/repos/${repo}/releases/latest`, method: \"GET\" });\n  if (r.status !== 200) throw new Error(`${r.status}: ${r.body}`);\n  const tag = JSON.parse(r.body).tag_name;\n  Host.outputString(JSON.stringify({ wake: tag !== current, note: tag }));\n}\nmodule.exports = { check };\n```\n\n`deployed: {\"contains\": \"<sha>\"}` is for a fix to sloppod itself that you need live before acting on it: the wait fires once a runtime replica is up whose build has that commit of sloppod's repository in its history, as a deploy brings it; act once `.sloppod/runtime.json` names that build. When it already has, `wait_for` says so and sets no wait.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reason": {"type": "string", "description": "What you wait for and why, a line under 300 characters; the user sees it"},
                    "until": {"type": "string", "description": "When the timer runs out: an RFC 3339 time, or a duration from now like \"30m\", \"2h\", \"3d\" or \"1w\". At least 10 minutes and at most 30 days away, unless the deployment sets otherwise"},
                    "events": {
                        "type": "array",
                        "maxItems": EVENTS_LIMIT,
                        "description": "GitHub or Forgejo webhook events that also end the wait, the first one to arrive",
                        "items": {
                            "type": "object",
                            "properties": {
                                "event": {"type": "string", "description": "The webhook event's name, e.g. pull_request, workflow_run, issue_comment, issues, release"},
                                "repo": {"type": "string", "description": "owner/name, or host/owner/name on a Forgejo"},
                                "filter": {"type": "string", "description": "A CEL expression on `payload` (and `event`) that has to be true"},
                            },
                            "required": ["event", "repo"],
                        },
                    },
                    "check": {
                        "type": "object",
                        "description": "A check that also ends the wait, once a run of it says to wake",
                        "properties": {
                            "module": {"type": "string", "description": "The path of its .wasm file in your workspace"},
                            "every": {"type": "string", "description": "How often it runs, like \"15m\", \"1h\" or \"1d\""},
                            "config": {"description": "JSON it's given as its input"},
                        },
                        "required": ["module", "every"],
                    },
                    "deployed": {
                        "type": "object",
                        "description": "A deploy that also ends the wait",
                        "properties": {
                            "contains": {"type": "string", "description": "The sloppod commit the runtime's build has to have in its history"},
                        },
                        "required": ["contains"],
                    },
                    "pull": {
                        "type": "object",
                        "description": "A pull request whose checks also end the wait",
                        "properties": {
                            "repo": {"type": "string", "description": "owner/name, or host/owner/name on a Forgejo"},
                            "number": {"type": "integer"},
                            "checks": {"type": "string", "enum": ["done", "failed"]},
                        },
                        "required": ["repo", "number"],
                    },
                },
                "required": ["reason"],
            },
        }),
        json!({
            "name": STOP_WAITING,
            "description": "End one of your waits without it firing, e.g. when what you waited for no longer matters or you found out otherwise.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string", "description": "The wait's id, from `wait_for` or `list_waits`"}},
                "required": ["id"],
            },
        }),
        json!({
            "name": LIST_WAITS,
            "description": "List this session's open waits, with their ids, reasons, timers and events.",
            "inputSchema": {"type": "object", "properties": {}},
        }),
    ]
}

pub async fn call(
    state: &AppState,
    row: &db::SessionRow,
    name: &str,
    arguments: &Value,
) -> Result<String, String> {
    match name {
        WAIT_FOR => wait_for(state, row, arguments).await,
        STOP_WAITING => stop_waiting(state, row.id, arguments).await,
        LIST_WAITS => list(state, row.id).await,
        _ => Err(format!("{name} isn't a wait tool")),
    }
}

async fn wait_for(
    state: &AppState,
    row: &db::SessionRow,
    arguments: &Value,
) -> Result<String, String> {
    let reason = arguments["reason"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or("give the `reason` you wait, which the user sees")?;
    if reason.contains('\n') || reason.chars().count() > REASON_LIMIT {
        return Err(format!(
            "keep the reason to one line under {REASON_LIMIT} characters"
        ));
    }
    let now = Utc::now();
    let limits = Limits::of(state);
    let until = match arguments["until"].as_str().map(str::trim) {
        Some(given) if !given.is_empty() => limits.check(parse_until(given, now)?, now)?,
        _ => now + limits.default,
    };
    let events = parse_events(&arguments["events"])?;
    if !events.is_empty() {
        check_events(state, row, &events).await?;
    }
    let deployed = parse_deployed(&arguments["deployed"])?;
    if let Some(commit) = &deployed {
        let build = state.config.build.as_deref().ok_or(
            "this runtime reports no build, so it can't tell which commits it has; wait on a time instead",
        )?;
        let github = state.credentials.github(&row.owner).await.map_err(|_| {
            "telling whether a build has a commit takes the owner's GitHub App, and they have none; wait on a time instead"
                .to_owned()
        })?;
        let repo = &state.config.source_repo;
        if has_commit(&github, repo, build, commit).await? {
            return Ok(format!(
                "No wait was set: the runtime's build ({build}) already has {commit} in its history, so it's deployed."
            ));
        }
    }
    let check = match &arguments["check"] {
        Value::Null => None,
        given => Some(check::prepare(state, row.id, given).await?),
    };
    let pull = match &arguments["pull"] {
        Value::Null => None,
        given => match pull::prepare(state, row, given).await? {
            pull::Prepared::Follow {
                pull,
                read_at,
                next_at,
            } => Some((pull, read_at, next_at)),
            pull::Prepared::Already(answer) => return Ok(answer),
        },
    };
    let wait = waits::insert_with(
        &state.db,
        row.id,
        reason,
        until,
        &events,
        check.as_ref().map(|c| c.new_check(Utc::now())).as_ref(),
        deployed.as_deref(),
        pull.as_ref()
            .map(|(pull, read_at, next_at)| waits::NewPull {
                pull,
                next_at: *next_at,
                read_at: *read_at,
            })
            .as_ref(),
    )
    .await
    .map_err(failure_message)?;
    if let Err(e) = waits::set_parks(&state.db, row.id, true).await {
        tracing::warn!(session = %row.id, error = %e, "noting a session parks for its waits");
    }
    state.events.emit(row.id, crate::events::wait("set"));
    state.hub.broadcast_session(row.id).await;
    let events = if events.is_empty() {
        String::new()
    } else {
        format!(", or until {}", describe_events(&events))
    };
    let pull = pull
        .map(|(p, _, _)| format!(", or until {}", pull::describe(&p)))
        .unwrap_or_default();
    let check = check.map(|c| c.describe()).unwrap_or_default();
    let quiet = match state.config.wait_park_after {
        d if d == chrono::Duration::minutes(1) => "a minute".to_owned(),
        d => period(d),
    };
    let deployed = deployed
        .map(|commit| format!(", or until a deploy brings {commit}"))
        .unwrap_or_default();
    Ok(format!(
        "Waiting (wait {}) until {} at the latest{events}{pull}{}{deployed}.{check} The session parks once you've been quiet for {quiet}, and the first condition to fire wakes it with a notice. `stop_waiting` ends the wait; `list_waits` lists your open ones.",
        wait.id,
        time(until),
        if check.is_empty() {
            ""
        } else {
            ", or until its check says to wake"
        },
    ))
}

/// When a wait's timer may run out, as the deployment sets it.
struct Limits {
    min: chrono::Duration,
    default: chrono::Duration,
    max: chrono::Duration,
}

impl Limits {
    fn of(state: &AppState) -> Self {
        Self {
            min: state.config.wait_min,
            default: state.config.wait_default,
            max: state.config.wait_max,
        }
    }

    fn check(&self, until: DateTime<Utc>, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
        if until < now + self.min {
            return Err(format!(
                "the timer has to be at least {} away",
                period(self.min)
            ));
        }
        if until > now + self.max {
            return Err(format!(
                "the timer can be at most {} away; wait again once it runs out if you still need to",
                period(self.max)
            ));
        }
        Ok(until)
    }
}

/// A period as people write it: `10 minutes`, `7 days`.
fn period(d: chrono::Duration) -> String {
    let s = d.num_seconds();
    let (n, unit) = [(86_400, "day"), (3_600, "hour"), (60, "minute")]
        .into_iter()
        .find(|(size, _)| s >= *size && s % size == 0)
        .map_or((s, "second"), |(size, unit)| (s / size, unit));
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// An RFC 3339 time, or a duration from `now` like `30m`, `2h`, `3d` or `1w`.
fn parse_until(given: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    if let Ok(at) = DateTime::parse_from_rfc3339(given) {
        return Ok(at.with_timezone(&Utc));
    }
    let wrong = || {
        format!("`until` is an RFC 3339 time or a duration like 30m, 2h, 3d or 1w, not {given:?}")
    };
    let span = parse_span(given).map_err(|_| wrong())?;
    now.checked_add_signed(span).ok_or_else(wrong)
}

/// A duration like `30m`, `2h`, `3d` or `1w`.
fn parse_span(given: &str) -> Result<chrono::Duration, ()> {
    let split = given.find(|c: char| !c.is_ascii_digit()).ok_or(())?;
    let amount: i64 = given[..split].parse().map_err(|_| ())?;
    match given[split..].trim() {
        "s" | "sec" | "secs" | "seconds" => chrono::Duration::try_seconds(amount),
        "m" | "min" | "mins" | "minutes" => chrono::Duration::try_minutes(amount),
        "h" | "hours" => chrono::Duration::try_hours(amount),
        "d" | "days" => chrono::Duration::try_days(amount),
        "w" | "weeks" => chrono::Duration::try_weeks(amount),
        _ => None,
    }
    .ok_or(())
}

fn parse_events(given: &Value) -> Result<Vec<WaitEvent>, String> {
    if given.is_null() {
        return Ok(Vec::new());
    }
    let events: Vec<WaitEvent> = serde_json::from_value(given.clone())
        .map_err(|e| format!("`events` is a list of {{event, repo, filter?}}: {e}"))?;
    if events.len() > EVENTS_LIMIT {
        return Err(format!("a wait listens for at most {EVENTS_LIMIT} events"));
    }
    events
        .into_iter()
        .map(|e| {
            let filter = e
                .filter
                .map(|f| f.trim().to_owned())
                .filter(|f| !f.is_empty());
            if let Some(filter) = &filter {
                if filter.chars().count() > FILTER_LIMIT {
                    return Err(format!("keep a filter under {FILTER_LIMIT} characters"));
                }
                compile(filter)
                    .map_err(|e| format!("the filter {filter:?} isn't CEL that compiles: {e}"))?;
            }
            Ok(WaitEvent {
                event: e.event.trim().to_owned(),
                repo: e.repo.trim().to_owned(),
                filter,
            })
        })
        .collect()
}

/// The commit `deployed: {contains}` waits for, lowercased: a commit's sha, in full or cut to at least 7 characters.
fn parse_deployed(given: &Value) -> Result<Option<String>, String> {
    if given.is_null() {
        return Ok(None);
    }
    let commit = given["contains"]
        .as_str()
        .map(|c| c.trim().to_ascii_lowercase())
        .ok_or(
            "`deployed` is {\"contains\": \"<sha>\"}, the sloppod commit a deploy has to bring",
        )?;
    if !(7..=40).contains(&commit.len()) || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "`deployed.contains` is a commit's sha (at least 7 hex digits), not {commit:?}"
        ));
    }
    Ok(Some(commit))
}

/// Whether the runtime's `build` (a commit or tag of `repo`) has `commit` in its history.
async fn has_commit(
    github: &GitHubApp,
    repo: &str,
    build: &str,
    commit: &str,
) -> Result<bool, String> {
    match github.descends_from_public(repo, commit, build).await {
        Ok(Some(has)) => Ok(has),
        Ok(None) => Err(format!(
            "GitHub knows no commit {commit} on {repo}, or not the runtime's build ({build})"
        )),
        Err(e) => Err(format!(
            "couldn't compare {commit} with the runtime's build ({build}) on {repo}: {e}"
        )),
    }
}

/// Whether the session can listen for `events`, on repositories it holds a grant for: on GitHub, the owner's GitHub App
/// has a webhook, subscribes to each event, and is installed on each repository; on a Forgejo, one of the owner's
/// Forgejos on its host has a webhook secret set, and the event is one a Forgejo sends.
async fn check_events(
    state: &AppState,
    row: &db::SessionRow,
    events: &[WaitEvent],
) -> Result<(), String> {
    let context = row.context();
    for event in events {
        if RepoName::parse(&event.repo).is_none() {
            return Err(format!(
                "{:?} isn't a repository's owner/name, or host/owner/name on a Forgejo",
                event.repo
            ));
        }
        if !context.repos().any(|r| same_repo(r, &event.repo)) {
            return Err(format!(
                "this session holds no grant for {}; ask for one (`request_repository`) to wait on its events",
                event.repo
            ));
        }
    }
    let (on_forgejo, events): (Vec<&WaitEvent>, Vec<&WaitEvent>) =
        events.iter().partition(|e| is_hosted(&e.repo));
    check_forgejo_events(state, row, &on_forgejo).await?;
    if events.is_empty() {
        return Ok(());
    }
    let app = state.credentials.github(&row.owner).await.map_err(|_| {
        "events come from the owner's GitHub App, and they have none; wait on a time instead"
            .to_owned()
    })?;
    if !state
        .credentials
        .has_webhook(&row.owner)
        .await
        .map_err(failure_message)?
    {
        return Err("the owner's GitHub App has no webhook secret set in sloppod, so its events don't reach it; wait on a time instead, and tell the user that setting the webhook up (docs/deploy.md) lets sessions wait on events".into());
    }
    let subscribed = app
        .events()
        .await
        .map_err(|e| format!("couldn't read which events the GitHub App subscribes to: {e}"))?;
    for event in events {
        if !subscribed.contains(&event.event) {
            return Err(format!(
                "the GitHub App doesn't subscribe to `{}` events, so none would arrive; it subscribes to: {}",
                event.event,
                subscribed.join(", ")
            ));
        }
        match app.installed_on(&event.repo).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "the GitHub App isn't installed on {}, so its events don't reach sloppod; wait on a time and check then",
                    event.repo
                ));
            }
            Err(e) => {
                return Err(format!(
                    "couldn't tell whether the GitHub App is installed on {}: {e}",
                    event.repo
                ));
            }
        }
    }
    Ok(())
}

/// Whether the session can listen for `events` on Forgejos. Which events a repository's webhook sends, and whether it
/// has one, only its administrators can read, so that isn't checked.
async fn check_forgejo_events(
    state: &AppState,
    row: &db::SessionRow,
    events: &[&WaitEvent],
) -> Result<(), String> {
    for event in events {
        let host = RepoName::parse(&event.repo)
            .and_then(|name| name.host)
            .unwrap_or_default();
        if !crate::webhooks::FORGEJO_EVENTS.contains(&event.event.as_str()) {
            return Err(format!(
                "a Forgejo sends no `{}` events; it sends: {}",
                event.event,
                crate::webhooks::FORGEJO_EVENTS.join(", ")
            ));
        }
        if !state
            .credentials
            .has_forgejo_webhook(&row.owner, host)
            .await
            .map_err(failure_message)?
        {
            return Err(format!(
                "the owner's Forgejo on {host} has no webhook secret set in sloppod, so its events don't reach it; wait on a time instead, and tell the user that setting a webhook up (docs/deploy.md) lets sessions wait on events"
            ));
        }
    }
    Ok(())
}

static ENV: LazyLock<Arc<cel::Env>> = LazyLock::new(|| Arc::new(cel::Env::stdlib()));

fn compile(filter: &str) -> Result<cel::Program, String> {
    ENV.compile(filter).map_err(|e| e.to_string())
}

/// Whether `filter` holds of a delivery of `kind` whose payload is `payload`. One that fails, e.g. on a field the
/// payload lacks, or takes too long, doesn't.
fn holds(filter: &str, kind: &str, payload: &cel::Value) -> bool {
    let Ok(program) = compile(filter) else {
        return false;
    };
    let deadline = cel::Deadline::after(FILTER_TIME);
    let mut context = cel::Context::with_env(ENV.clone());
    context.add_variable_from_value("payload", payload.clone());
    context.add_variable_from_value("event", kind.to_owned());
    context.set_interrupt(&deadline);
    matches!(program.execute(&context), Ok(cel::Value::Bool(true)))
}

fn describe_events(events: &[WaitEvent]) -> String {
    let each: Vec<String> = events
        .iter()
        .map(|e| match &e.filter {
            Some(filter) => format!("`{}` on {} where `{filter}`", e.event, e.repo),
            None => format!("`{}` on {}", e.event, e.repo),
        })
        .collect();
    each.join(" or ")
}

fn time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

async fn stop_waiting(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id = arguments["id"]
        .as_str()
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or("give the wait's `id`, as `wait_for` or `list_waits` gave it")?;
    let ended = waits::end(&state.db, session, id, "stopped", None, None)
        .await
        .map_err(failure_message)?
        .ok_or("no such open wait of yours; `list_waits` lists them")?;
    ended_quietly(state, &ended).await;
    Ok("Stopped: the wait is over without firing.".into())
}

async fn list(state: &AppState, session: Uuid) -> Result<String, String> {
    let open = waits::open(&state.db, session)
        .await
        .map_err(failure_message)?;
    if open.is_empty() {
        return Ok("No open waits.".into());
    }
    let lines: Vec<String> = open
        .iter()
        .map(|w| {
            let events = w.events();
            let events = if events.is_empty() {
                String::new()
            } else {
                format!(", or {}", describe_events(&events))
            };
            let check = match (w.check_every_secs, w.check_runs().first()) {
                (Some(every), last) => format!(
                    ", or its check (every {}{})",
                    period(chrono::Duration::seconds(every.into())),
                    match last {
                        Some(run) => match &run.error {
                            Some(e) => format!("; its last run failed: {e}"),
                            None => format!(
                                "; its last run said {}{}",
                                if run.wake { "to wake" } else { "not yet" },
                                run.note
                                    .as_ref()
                                    .map(|n| format!(": {n}"))
                                    .unwrap_or_default()
                            ),
                        },
                        None => String::new(),
                    }
                ),
                (None, _) => String::new(),
            };
            let pull = w
                .pull()
                .map(|p| format!(", or {}", pull::describe(&p)))
                .unwrap_or_default();
            let deployed = w
                .deployed
                .as_ref()
                .map(|c| format!(", or a deploy that brings {c}"))
                .unwrap_or_default();
            format!(
                "- {}: \"{}\", until {}{events}{pull}{check}{deployed} (set {})",
                w.id,
                w.reason,
                time(w.until),
                time(w.created_at)
            )
        })
        .collect();
    Ok(format!("Open waits:\n{}", lines.join("\n")))
}

/// Notes a wait that ended without firing: its event and span, and the session's count of open waits.
async fn ended_quietly(state: &AppState, wait: &WaitRow) {
    trace(state, wait);
    state.hub.broadcast_session(wait.session_id).await;
}

/// The event and span of a wait that ended.
fn trace(state: &AppState, wait: &WaitRow) {
    let how = wait.ended_how.as_deref().unwrap_or("ended");
    state.events.emit(wait.session_id, crate::events::wait(how));
    let mut span = crate::traces::Written::new(
        "sloppod.session.wait",
        wait.created_at,
        wait.ended_at.unwrap_or_else(Utc::now),
    )
    .attribute("sloppod.wait.id", wait.id.to_string())
    .attribute("sloppod.wait.end", how.to_owned())
    .attribute("sloppod.wait.events", wait.events().len() as i64)
    .attribute("sloppod.wait.check", wait.check_every_secs.is_some())
    .attribute("sloppod.wait.pull", wait.pull().is_some())
    .attribute("sloppod.wait.deployed", wait.deployed.is_some());
    if let Some(event) = wait.fired.as_ref().and_then(|f| f["event"].as_str()) {
        span = span.attribute("sloppod.wait.event", event.to_owned());
    }
    state.traces.finished_about(wait.session_id, span);
}

/// A wait fired: its ending is noted, and its session told.
async fn fired(state: &AppState, wait: &WaitRow) {
    trace(state, wait);
    tracing::info!(session = %wait.session_id, wait = %wait.id, how = ?wait.ended_how, "a wait fired");
    claim_and_tell(&state.db, &state.hub, state.replica, wait).await;
}

/// Claims a wait's notice for `replica` and tells its session ([`tell`]), unless another replica tells it.
async fn claim_and_tell(db: &PgPool, hub: &Arc<Hub>, replica: Uuid, wait: &WaitRow) {
    match waits::claim_notice(db, wait.id, replica).await {
        Ok(Some(claimed)) => tell(db, hub, &claimed).await,
        // Another replica tells it, or already has.
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(wait = %wait.id, error = %e, "claiming a wait's notice; trying again later")
        }
    }
}

/// Tells a wait's session that it fired, under the claim on the wait's notice it was taken with (ADR 38), as news it
/// has to act on, which wakes it if it's parked (as news does, so not a deleted session, a sub-session at its tree's
/// limit, one waiting on a usage limit or one an autopilot run holds: the notice waits for its next wake), then marks it
/// told under that claim and counts the wake. The notice is queued only while the claim is current and its session's
/// queue hasn't taken it before, so a copy from a stale or second teller is dropped. Until it's marked told it stays
/// with the wait, for [`tell_untold`] to try again, through a restart too.
async fn tell(db: &PgPool, hub: &Arc<Hub>, wait: &WaitRow) {
    let Some(notice) = wait.notice.clone() else {
        return;
    };
    let receipt = Receipt::wait(wait.id, wait.claim);
    if !hub.notify_once(wait.session_id, notice, &receipt).await {
        tracing::warn!(session = %wait.session_id, wait = %wait.id, "a wait's notice wasn't kept; trying again later");
        return;
    }
    match waits::told(db, wait.id, wait.claim).await {
        Ok(true) => hub.broadcast_session(wait.session_id).await,
        // A newer claim took it over; its teller marks it.
        Ok(false) => {}
        // Tried again under a new claim, whose copy the receipt drops.
        Err(e) => tracing::warn!(wait = %wait.id, error = %e, "noting a wait's notice was told"),
    }
}

/// How long a fired wait's notice is left to the path that fired it before [`tell_untold`] tries it.
const UNTOLD_AFTER: chrono::Duration = chrono::Duration::minutes(1);

/// Tells the sessions of waits that fired but whose notice wasn't marked told: the runtime stopped in between, or
/// keeping the session's queue failed. Each is claimed first, so another replica doing the same tells others.
async fn tell_untold(state: &AppState) {
    let untold =
        match waits::claim_untold(&state.db, Utc::now() - UNTOLD_AFTER, state.replica).await {
            Ok(untold) => untold,
            Err(e) => {
                tracing::warn!(error = %e, "claiming fired waits whose sessions weren't told");
                return;
            }
        };
    for wait in untold {
        tell(&state.db, &state.hub, &wait).await;
    }
}

fn timer_notice(wait: &WaitRow) -> String {
    let events = wait.events();
    let mut before: Vec<String> = Vec::new();
    if !events.is_empty() {
        before.push(describe_events(&events));
    }
    if let Some(commit) = &wait.deployed {
        before.push(format!("a deploy brought {commit}"));
    }
    if let Some(pull) = wait.pull() {
        before.push(format!(
            "the checks of {}#{} came out",
            pull.repo, pull.number
        ));
    }
    let before = if before.is_empty() {
        String::new()
    } else {
        format!(", before {}", before.join(" or "))
    };
    format!(
        "sloppod: your wait {} (\"{}\") fired: its timer ran out ({}){before}. Check whether what you waited for happened. {OVER}",
        wait.id,
        wait.reason,
        time(wait.until)
    )
}

/// How every notice of a wait that fired ends: the tool's description says waits are one-shot, so this only reminds.
pub(crate) const OVER: &str = "It's over: set a new one if you still need to wait.";

fn event_notice(wait: &WaitRow, event: &WaitEvent, payload: &Value) -> String {
    let action = payload["action"]
        .as_str()
        .map(|a| format!(" (action `{a}`)"))
        .unwrap_or_default();
    let filter = event
        .filter
        .as_ref()
        .map(|f| format!(" and its filter `{f}` held"))
        .unwrap_or_default();
    let url = object_url(&event.event, payload)
        .map(|u| format!(" {u}"))
        .unwrap_or_default();
    format!(
        "sloppod: your wait {} (\"{}\") fired: a `{}` event{action} came on {}{filter}.{url}\nIts payload, trimmed:\n```json\n{}\n```\n{OVER}",
        wait.id,
        wait.reason,
        event.event,
        event.repo,
        trimmed(payload)
    )
}

/// The web page of what a delivery is about: a comment or review where it's about one, else its object, else its
/// repository.
fn object_url<'a>(kind: &str, payload: &'a Value) -> Option<&'a str> {
    [
        "comment",
        "review",
        kind,
        "pull_request",
        "issue",
        "release",
        "workflow_run",
        "check_run",
        "discussion",
        // A Forgejo's CI.
        "job",
        "run",
    ]
    .iter()
    .find_map(|key| payload[*key]["html_url"].as_str())
    .or_else(|| payload["repository"]["html_url"].as_str())
    .or_else(|| payload["run"]["repository"]["html_url"].as_str())
}

/// A delivery's payload, without what's in every one and says little (API URLs, node ids, the repository's and
/// accounts' details), cut to [`PAYLOAD_LIMIT`].
fn trimmed(payload: &Value) -> String {
    fn trim(value: &Value) -> Value {
        match value {
            // An account, GitHub's or a Forgejo's: its login says who.
            Value::Object(o)
                if o.contains_key("login")
                    && (o.contains_key("node_id") || o.contains_key("avatar_url")) =>
            {
                o["login"].clone()
            }
            Value::Object(o) => Value::Object(
                o.iter()
                    .filter(|(k, _)| {
                        k.as_str() != "node_id"
                            && (!k.ends_with("_url") || k.as_str() == "html_url")
                    })
                    .map(|(k, v)| (k.clone(), trim(v)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(trim).collect()),
            // A long text (a pull request's description, say) would leave no room for the rest.
            Value::String(s) => match s.char_indices().nth(TEXT_LIMIT) {
                Some((at, _)) => Value::String(format!("{}…", &s[..at])),
                None => value.clone(),
            },
            other => other.clone(),
        }
    }
    let mut payload = payload.clone();
    if let Some(o) = payload.as_object_mut() {
        for key in ["organization", "enterprise", "installation"] {
            o.remove(key);
        }
        if let Some(name) = o
            .get("repository")
            .and_then(|r| r["full_name"].as_str())
            .map(str::to_owned)
        {
            o.insert("repository".into(), Value::String(name));
        }
    }
    let text = serde_json::to_string_pretty(&trim(&payload)).unwrap_or_default();
    match text.char_indices().nth(PAYLOAD_LIMIT) {
        Some((at, _)) => format!("{}\n… (trimmed)", &text[..at]),
        None => text,
    }
}

/// Fires the waits whose timers have run out, and tells the sessions of those that fired untold, every [`EVERY`] (or
/// `wait_tick`) and at startup, until the replica starts to stop (ADR 38): a tick under way then finishes, telling what
/// it ended before the hub drains ([`ending`]), and another replica's loop fires the rest. Waiting pull requests are
/// read by [`pull::run`].
pub async fn run(state: AppState) {
    let mut every = tokio::time::interval(state.config.wait_tick.unwrap_or(EVERY));
    tokio::spawn(run_deployed(state.clone()));
    loop {
        every.tick().await;
        let Some(_ending) = ending(&state.hub, state.replica) else {
            return;
        };
        tell_untold(&state).await;
        for wait in end_due(&state.db, Utc::now()).await {
            fired(&state, &wait).await;
        }
    }
}

/// How long asking GitHub about one wait's commit may take, so an outage doesn't hold up the others for long.
const DEPLOYED_ASK_TIME: Duration = Duration::from_secs(15);

/// Fires the waits for a deploy that this runtime's build brings, every [`EVERY`] (or `wait_tick`) and at startup, on
/// a loop of its own, since it asks GitHub and the timers' loop mustn't wait on that. A build doesn't change while the
/// runtime runs, so each wait is asked about once (`checked`), unless asking failed: at startup, which is what a
/// deploy is, and for the waits set since, on this replica or another.
async fn run_deployed(state: AppState) {
    let Some(build) = state.config.build.clone() else {
        return;
    };
    let mut every = tokio::time::interval(state.config.wait_tick.unwrap_or(EVERY));
    let mut checked = HashSet::new();
    loop {
        every.tick().await;
        check_deployed(&state, &build, &mut checked).await;
    }
}

async fn check_deployed(state: &AppState, build: &str, checked: &mut HashSet<Uuid>) {
    let repo = state.config.source_repo.as_str();
    let has = |owner: String, commit: String| async move {
        let ask = async {
            let github = state.credentials.github(&owner).await?;
            github.descends_from_public(repo, &commit, build).await
        };
        tokio::time::timeout(DEPLOYED_ASK_TIME, ask)
            .await
            .map_err(|_| anyhow::anyhow!("GitHub took over {DEPLOYED_ASK_TIME:?}"))?
    };
    let fire = |wait: WaitRow| async move { fired(state, &wait).await };
    end_deployed(
        &state.db,
        &state.hub,
        state.replica,
        build,
        checked,
        has,
        fire,
    )
    .await;
}

/// Ends the open waits for a deploy whose commit `build` has, as `has` says for the wait's owner and commit, each
/// with the notice its session gets. Those `build` lacks, or that GitHub knows nothing of, go into `checked` and aren't
/// asked about again; those whose asking failed (GitHub or the owner's App unreachable) are, next time. Each is ended and
/// told (`fire`) as the work of [`ending`], which `replica` stopping waits for, before the next is asked about, so a
/// slow answer doesn't hold up the drain with a notice untold; once it starts to stop, it ends none. Returns those it
/// ended.
async fn end_deployed<F, G>(
    db: &PgPool,
    hub: &Hub,
    replica: Uuid,
    build: &str,
    checked: &mut HashSet<Uuid>,
    has: impl Fn(String, String) -> F,
    fire: impl Fn(WaitRow) -> G,
) -> Vec<WaitRow>
where
    F: Future<Output = anyhow::Result<Option<bool>>>,
    G: Future<Output = ()>,
{
    let open = match waits::open_deployed(db).await {
        Ok(open) => open,
        Err(e) => {
            tracing::warn!(error = %e, "listing the waits for a deploy");
            return Vec::new();
        }
    };
    checked.retain(|id| open.iter().any(|(w, _)| w.id == *id));
    let mut ended = Vec::new();
    for (wait, owner) in open {
        let Some(commit) = wait.deployed.as_deref() else {
            continue;
        };
        if checked.contains(&wait.id) {
            continue;
        }
        match has(owner, commit.to_owned()).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                checked.insert(wait.id);
                continue;
            }
            Ok(None) => {
                tracing::warn!(wait = %wait.id, commit, build, "can't tell whether the build has a wait's commit");
                checked.insert(wait.id);
                continue;
            }
            Err(e) => {
                tracing::warn!(wait = %wait.id, error = %e, "asking whether the build has a wait's commit; trying again later");
                continue;
            }
        }
        let notice = deployed_notice(&wait, commit, build);
        let what = json!({"commit": commit, "build": build});
        let Some(_ending) = ending(hub, replica) else {
            return ended;
        };
        match waits::end(
            db,
            wait.session_id,
            wait.id,
            "deployed",
            Some(&what),
            Some(&notice),
        )
        .await
        {
            Ok(Some(wait)) => {
                fire(wait.clone()).await;
                ended.push(wait);
            }
            // A timer, an event or a stop got there first.
            Ok(None) => {}
            Err(e) => tracing::warn!(wait = %wait.id, error = %e, "ending a wait a deploy fired"),
        }
    }
    ended
}

fn deployed_notice(wait: &WaitRow, commit: &str, build: &str) -> String {
    format!(
        "sloppod: your wait {} (\"{}\") fired: a runtime replica on build {build}, which has {commit} in its history, is up. Your pod may stay linked to an older replica for a minute: check that `.sloppod/runtime.json` names {build} before acting on it. {OVER}",
        wait.id, wait.reason
    )
}

/// Ends the waits whose timer has run out by `now`, each with the notice its session gets.
async fn end_due(db: &PgPool, now: DateTime<Utc>) -> Vec<WaitRow> {
    let due = match waits::due(db, now).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "listing waits whose timer ran out");
            return Vec::new();
        }
    };
    let mut ended = Vec::new();
    for wait in due {
        let notice = timer_notice(&wait);
        match waits::end(db, wait.session_id, wait.id, "time", None, Some(&notice)).await {
            Ok(Some(wait)) => ended.push(wait),
            // An event or a stop got there first.
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(wait = %wait.id, error = %e, "ending a wait whose timer ran out")
            }
        }
    }
    ended
}

/// Ends the waits a delivery fires, and tells their sessions; then reads again the checks of the waiting pull requests
/// it may have changed. `ending` was taken as the delivery came ([`ending`]), so a replica that starts to stop lets it
/// finish before its hub drains. One that came after that (on a connection still open, or before its readiness failing
/// reached the Service) has none: its waits are ended all the same, since no other replica gets the delivery, and a
/// notice the draining hub can't queue is told by another replica's [`tell_untold`].
pub async fn delivered(state: &AppState, delivery: &Delivery, ending: Option<Ending>) {
    for wait in end_delivered(&state.db, delivery).await {
        fired(state, &wait).await;
    }
    drop(ending);
    pull::delivered(state, delivery).await;
}

/// Ends the waits a delivery fires, each with the notice its session gets: those of sessions owned by whoever's
/// GitHub App signed it, listening for its event on its repository with a filter that holds of it, whose session still
/// holds a grant for the repository.
async fn end_delivered(db: &PgPool, delivery: &Delivery) -> Vec<WaitRow> {
    let Some(repo) = delivery.repo.as_deref() else {
        return Vec::new();
    };
    let listening = match waits::listening(db, &delivery.owners, &delivery.kind, repo).await {
        Ok(listening) => listening,
        Err(e) => {
            tracing::warn!(error = %e, "listing the waits a GitHub delivery may end");
            return Vec::new();
        }
    };
    if listening.is_empty() {
        return Vec::new();
    }
    let payload = match cel::to_value(&delivery.payload) {
        Ok(payload) => payload,
        Err(e) => {
            tracing::warn!(error = %e, "reading a GitHub delivery for waits' filters");
            return Vec::new();
        }
    };
    let mut ended = Vec::new();
    for wait in listening {
        let Some(event) = wait.events().into_iter().find(|e| {
            e.event == delivery.kind
                && same_repo(&e.repo, repo)
                && e.filter
                    .as_deref()
                    .is_none_or(|f| holds(f, &delivery.kind, &payload))
        }) else {
            continue;
        };
        match db::get_session(db, wait.session_id).await {
            Ok(Some(session)) if session.context().repos().any(|r| same_repo(r, repo)) => {}
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(wait = %wait.id, error = %e, "reading the session of a wait");
                continue;
            }
        }
        let what = json!({
            "event": delivery.kind,
            "repo": repo,
            "action": delivery.payload["action"],
            "url": object_url(&delivery.kind, &delivery.payload),
        });
        let notice = event_notice(&wait, &event, &delivery.payload);
        match waits::end(
            db,
            wait.session_id,
            wait.id,
            "event",
            Some(&what),
            Some(&notice),
        )
        .await
        {
            Ok(Some(wait)) => ended.push(wait),
            Ok(None) => {}
            Err(e) => tracing::warn!(wait = %wait.id, error = %e, "ending a wait an event fired"),
        }
    }
    ended
}

/// Parks the work sessions, sub-sessions included, that have an open wait and have been quiet for `wait_park_after`,
/// unless the user woke them or wrote to them since they last set a wait or were woken for news. The hub's quiet check
/// says whether something of the agent's (a turn, the queue, a permission request, a command) keeps one up.
pub async fn park(state: &AppState) {
    let sessions = match waits::to_park(&state.db, Utc::now() - state.config.wait_park_after).await
    {
        Ok(sessions) => sessions,
        Err(e) => {
            tracing::warn!(error = %e, "listing sessions to park for their waits");
            return;
        }
    };
    // Each replica parks the sessions it owns, which decide from their live state (ADR 38).
    for session in state.hub.owned(sessions, |s| s.id).await {
        match lifecycle::park_quiet(state, &session, "waiting").await {
            Ok(true) => tracing::info!(session = %session.id, "parked a session for its waits"),
            Ok(false) => {}
            Err(e) => {
                tracing::info!(session = %session.id, error = %e, "not parking a waiting session now")
            }
        }
    }
}

/// Ends all of a session's open waits, as archiving it by hand does, and tells its agent, as information only.
pub async fn end_all(state: &AppState, session: Uuid, how: &str, why: &str) {
    let ended = match waits::end_all(&state.db, session, how).await {
        Ok(ended) => ended,
        Err(e) => {
            tracing::warn!(%session, error = %e, "ending a session's waits");
            return;
        }
    };
    if ended.is_empty() {
        return;
    }
    for wait in &ended {
        trace(state, wait);
    }
    let ids: Vec<String> = ended.iter().map(|w| w.id.to_string()).collect();
    state
        .hub
        .notify_info(
            session,
            format!("sloppod: {why}, which ended your waits {}.", ids.join(", ")),
        )
        .await;
    state.hub.broadcast_session(session).await;
}

/// `GET /sessions/{id}/waits`: the session's open waits, the soonest timer first.
pub async fn list_api(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let open: Vec<_> = waits::open(&state.db, id)
        .await?
        .iter()
        .map(WaitRow::to_api)
        .collect();
    Ok(Json(open))
}

/// `DELETE /sessions/{id}/waits/{wait}`: the user ends one of the session's open waits. Its agent is told, as
/// information only.
pub async fn end_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, wait)): Path<(Uuid, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let ended = waits::end(&state.db, id, wait, "ended", None, None)
        .await?
        .ok_or_else(|| ApiError::not_found("no such open wait"))?;
    ended_quietly(&state, &ended).await;
    state
        .hub
        .notify_info(
            id,
            format!(
                "sloppod: the user ended your wait {} (\"{}\"); it won't fire.",
                ended.id, ended.reason
            ),
        )
        .await;
    Ok(Json(ended.to_api()))
}

#[cfg(test)]
mod tests;
