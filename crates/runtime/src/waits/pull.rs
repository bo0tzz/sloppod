//! A wait on a pull request's checks (#72, ADR 5): `wait_for`'s `pull: {repo, number, checks?}` fires once every check
//! run and commit status on the pull request's head commit has finished (`checks: done`, the default), or already at
//! the first that fails (`checks: failed`), and its notice carries the head commit and each check's outcome. A check
//! suite is per workflow, so "all checks done" is no one webhook event: the runtime reads the pull request's checks
//! again at each delivery about its checks or its head, and every [`EVERY`] besides, since webhooks get missed. It reads
//! the head commit afresh each time, so a push that moves the head has the wait follow the new one. On a Forgejo
//! (ADR 40), the checks are the head's commit statuses, which its own CI sets too, and its runs finishing are what
//! deliveries say of them.
//!
//! GitHub publishes each workflow's checks as that workflow starts, so a read can see every check passed while another
//! workflow's are yet to appear: all passing fires the wait only once they still do [`SETTLE`] later. Reads are
//! ordered by when they started, on the database's clock; one that started before the last applied is dropped, so a
//! slow read of an old head can't fire the wait after it moved on.

use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde_json::{Value, json};
use sloppod_contracts::forge::{self, CheckState, Pull, PullState, RepoName, is_hosted};
use sloppod_contracts::same_repo;
use sloppod_db::waits::{self, WaitRow};
use sloppod_protocol::api::WaitPull;
use sqlx::PgPool;
use tracing::Instrument;

use super::OVER;
use crate::webhooks::Delivery;
use crate::{AppState, db};

/// How often a waiting pull request's checks are read again, whatever the webhook delivers.
pub const EVERY: chrono::Duration = chrono::Duration::minutes(5);
/// How long every check on a head must have stayed passed before that fires the wait.
pub const SETTLE: chrono::Duration = chrono::Duration::minutes(2);
/// How often due reads are looked for.
const TICK: Duration = Duration::from_secs(30);
/// How many waits' pull requests are read at one tick at most; the rest are read at the next.
const PER_TICK: i64 = 50;
/// How many are read at once.
const CONCURRENCY: usize = 4;
/// How many checks a notice lists; the rest are counted.
const LISTED: usize = 50;

const QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { \
    pullRequest(number: $number) { state url headRefOid commits(last: 1) { nodes { commit { oid statusCheckRollup { \
    contexts(first: 100) { totalCount nodes { __typename ... on CheckRun { databaseId name status conclusion completedAt } \
    ... on StatusContext { context state createdAt } } } } } } } } } }";

/// A pull request as its checks were read.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub url: String,
    pub head: String,
    pub checks: Vec<Check>,
    /// Whether its head commit has more checks than were read.
    pub partial: bool,
}

/// A check run or commit status on a head commit, and how it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub name: String,
    /// Which run or status this is: a re-run, or a status set again, is another.
    pub id: String,
    /// Its conclusion once it finished (`success`, `failure`, `skipped`, …), else its status (`queued`,
    /// `in_progress`, `pending`, …), in lower case.
    pub outcome: String,
    pub running: bool,
    pub failed: bool,
}

/// What GitHub's answer to [`QUERY`] says of the pull request.
pub fn observe(pull: &Value) -> Seen {
    let commit = &pull["commits"]["nodes"][0]["commit"];
    let contexts = &commit["statusCheckRollup"]["contexts"];
    let checks: Vec<Check> = contexts["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|node| {
            let lower = |v: &Value| v.as_str().unwrap_or("unknown").to_ascii_lowercase();
            if node["__typename"].as_str() == Some("StatusContext") {
                let state = lower(&node["state"]);
                Check {
                    name: node["context"].as_str().unwrap_or("?").to_owned(),
                    id: format!("status:{}", node["createdAt"]),
                    running: matches!(state.as_str(), "pending" | "expected"),
                    failed: matches!(state.as_str(), "failure" | "error"),
                    outcome: state,
                }
            } else {
                let status = lower(&node["status"]);
                let name = node["name"].as_str().unwrap_or("?").to_owned();
                let id = format!("run:{}:{}", node["databaseId"], node["completedAt"]);
                if status != "completed" {
                    return Check {
                        name,
                        id,
                        outcome: status,
                        running: true,
                        failed: false,
                    };
                }
                let conclusion = lower(&node["conclusion"]);
                Check {
                    name,
                    id,
                    failed: matches!(
                        conclusion.as_str(),
                        "failure"
                            | "timed_out"
                            | "cancelled"
                            | "startup_failure"
                            | "action_required"
                    ),
                    running: false,
                    outcome: conclusion,
                }
            }
        })
        .collect();
    let total = contexts["totalCount"].as_u64().unwrap_or(0);
    Seen {
        state: pull["state"].as_str().unwrap_or("OPEN").to_owned(),
        url: pull["url"].as_str().unwrap_or_default().to_owned(),
        head: pull["headRefOid"]
            .as_str()
            .or_else(|| commit["oid"].as_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        partial: total > checks.len() as u64,
        checks,
    }
}

/// How a pull request's checks came out, once that fires its wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every check finished, and none failed.
    Passed,
    /// One failed: once every check finished, or at once for `checks: failed`.
    Failed,
    /// The pull request was merged or closed.
    Closed,
}

impl Verdict {
    fn word(self, seen: &Seen) -> String {
        match self {
            Verdict::Passed => "passed".into(),
            Verdict::Failed => "failed".into(),
            Verdict::Closed => seen.state.to_ascii_lowercase(),
        }
    }
}

/// Whether `seen` fires a wait on the pull request's checks, with `checks` (`done` or `failed`). A head commit with no
/// checks yet doesn't: CI may not have started on it.
pub fn verdict(seen: &Seen, checks: &str) -> Option<Verdict> {
    if seen.state != "OPEN" {
        return Some(Verdict::Closed);
    }
    let failed = seen.checks.iter().any(|c| c.failed);
    if failed && checks == "failed" {
        return Some(Verdict::Failed);
    }
    if seen.checks.is_empty() || seen.partial || seen.checks.iter().any(|c| c.running) {
        return None;
    }
    Some(if failed {
        Verdict::Failed
    } else {
        Verdict::Passed
    })
}

/// What a Forgejo says of a pull request and its head's checks (ADR 40), as [`observe`] says of GitHub's answer. A
/// commit status has no id of its own there, so one run again and coming out the same isn't told apart.
pub fn observe_forgejo(pull: &Pull, checks: &[forge::Check]) -> Seen {
    let checks = checks
        .iter()
        .map(|check| {
            let outcome = match check.state {
                CheckState::Pending => "pending",
                CheckState::Success => "success",
                CheckState::Failure => "failure",
            };
            Check {
                name: check.name.clone(),
                id: format!("status:{}", check.url.as_deref().unwrap_or_default()),
                outcome: outcome.to_owned(),
                running: check.state == CheckState::Pending,
                failed: check.state == CheckState::Failure,
            }
        })
        .collect();
    Seen {
        state: match pull.state {
            PullState::Open => "OPEN",
            PullState::Merged => "MERGED",
            PullState::Closed => "CLOSED",
        }
        .to_owned(),
        url: pull.url.clone(),
        head: pull.head_sha.to_ascii_lowercase(),
        checks,
        partial: false,
    }
}

/// What `wait_for` is given as `pull`: `{repo, number, checks?}`.
pub fn parse(given: &Value) -> Result<WaitPull, String> {
    let wrong =
        || "`pull` is {repo: \"owner/name\", number, checks?: \"done\" | \"failed\"}".to_owned();
    let repo = given["repo"].as_str().map(str::trim).ok_or_else(wrong)?;
    if RepoName::parse(repo).is_none() {
        return Err(format!(
            "{repo:?} isn't a repository's owner/name, or host/owner/name on a Forgejo"
        ));
    }
    let number = given["number"]
        .as_u64()
        .or_else(|| given["number"].as_str().and_then(|n| n.trim().parse().ok()))
        .filter(|n| *n > 0)
        .ok_or_else(wrong)?;
    let checks = match given["checks"].as_str().map(str::trim) {
        None | Some("") | Some("done") => "done",
        Some("failed") => "failed",
        Some(other) => {
            return Err(format!(
                "`checks` is \"done\" (every check finished) or \"failed\" (the first to fail), not {other:?}"
            ));
        }
    };
    Ok(WaitPull {
        repo: repo.to_owned(),
        number,
        checks: checks.to_owned(),
        head: None,
        set_on: None,
        passed_at: None,
        passed_checks: None,
    })
}

/// The pull request's checks as its forge has them now, read as whoever the session acts as on the repository (ADR 29),
/// in a span naming the session and the credential, so the call is logged as theirs.
async fn read(state: &AppState, session: &db::SessionRow, pull: &WaitPull) -> anyhow::Result<Seen> {
    let credential = session
        .context()
        .repo_credential(&pull.repo)
        .map(str::to_owned);
    let span = sloppod_github::acting_span(&session.id.to_string(), None);
    span.in_scope(|| sloppod_github::record_credential(credential.as_deref()));
    read_as(state, session, pull, credential.as_deref())
        .instrument(span)
        .await
}

async fn read_as(
    state: &AppState,
    session: &db::SessionRow,
    pull: &WaitPull,
    credential: Option<&str>,
) -> anyhow::Result<Seen> {
    if is_hosted(&pull.repo) {
        let forgejo = state
            .credentials
            .forgejo_for(&session.owner, &pull.repo, credential)
            .await?;
        let (found, checks) = forgejo.pull_checks(&pull.repo, pull.number).await?;
        return Ok(observe_forgejo(&found, &checks));
    }
    let app = state
        .credentials
        .github_as(&session.owner, credential)
        .await?;
    let (owner, name) = pull
        .repo
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("not a repository: {}", pull.repo))?;
    let response = app
        .graphql(
            &pull.repo,
            QUERY,
            json!({"owner": owner, "name": name, "number": pull.number}),
        )
        .await?;
    let found = &response["data"]["repository"]["pullRequest"];
    anyhow::ensure!(
        found.is_object(),
        "GitHub has no pull request {}#{}",
        pull.repo,
        pull.number
    );
    Ok(observe(found))
}

/// What `wait_for` does with `pull`: the pull request to follow from its head commit now, with when that read started
/// and when its checks are read next, or, when they have already failed or the pull request closed, what `wait_for`
/// answers instead of setting the wait.
pub enum Prepared {
    Follow {
        pull: WaitPull,
        read_at: DateTime<Utc>,
        next_at: DateTime<Utc>,
    },
    Already(String),
}

pub async fn prepare(
    state: &AppState,
    session: &db::SessionRow,
    given: &Value,
) -> Result<Prepared, String> {
    let mut pull = parse(given)?;
    if !session.context().repos().any(|r| same_repo(r, &pull.repo)) {
        return Err(format!(
            "this session holds no grant for {}; ask for one (`request_repository`) to wait on its pull requests",
            pull.repo
        ));
    }
    let read_at = waits::clock(&state.db)
        .await
        .map_err(sloppod_base::api_error::failure_message)?;
    let seen = read(state, session, &pull).await.map_err(|e| {
        format!(
            "couldn't read the checks of {}#{}: {e}",
            pull.repo, pull.number
        )
    })?;
    let verdict = verdict(&seen, &pull.checks);
    if let Some(verdict @ (Verdict::Failed | Verdict::Closed)) = verdict {
        return Ok(Prepared::Already(format!(
            "No wait set: {} If you meant to wait on something else too, set the wait without `pull`.",
            outcome(&pull, &seen, verdict)
        )));
    }
    // All passed already: the wait fires once they still have a little later.
    let passed = verdict == Some(Verdict::Passed);
    pull.passed_at = passed.then(|| read_at.to_rfc3339());
    pull.passed_checks = passed.then(|| passed_checks(&seen));
    pull.head = Some(seen.head.clone());
    pull.set_on = Some(seen.head);
    Ok(Prepared::Follow {
        pull,
        read_at,
        next_at: read_at + if passed { SETTLE } else { EVERY },
    })
}

/// The pull request a wait follows, as `wait_for` and `list_waits` say it.
pub fn describe(pull: &WaitPull) -> String {
    let what = if pull.checks == "failed" {
        "a check on it fails or they all pass"
    } else {
        "every check on it has finished"
    };
    format!(
        "{}#{} until {what}{}",
        pull.repo,
        pull.number,
        pull.head
            .as_deref()
            .map(|h| format!(" (head {})", short(h)))
            .unwrap_or_default()
    )
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// What came of a pull request's checks: the pull request, its head commit, the verdict and each check's outcome.
fn outcome(pull: &WaitPull, seen: &Seen, verdict: Verdict) -> String {
    let failed: Vec<&str> = seen
        .checks
        .iter()
        .filter(|c| c.failed)
        .map(|c| c.name.as_str())
        .collect();
    let running = seen.checks.iter().filter(|c| c.running).count();
    let total = seen.checks.len();
    let summary = match verdict {
        Verdict::Passed => format!("all {total} checks finished and none failed"),
        Verdict::Failed => format!(
            "{} of {total} failed ({}){}",
            failed.len(),
            failed.join(", "),
            if running > 0 {
                format!(", and {running} still run")
            } else {
                String::new()
            }
        ),
        Verdict::Closed => format!(
            "it was {} before its checks came out: {} of {total} failed, {running} still run",
            seen.state.to_ascii_lowercase(),
            failed.len()
        ),
    };
    let moved = match pull.set_on.as_deref() {
        Some(first) if first != seen.head => {
            format!(
                " (a push moved its head from {} since the wait was set)",
                short(first)
            )
        }
        _ => String::new(),
    };
    let mut lines: Vec<String> = seen
        .checks
        .iter()
        .take(LISTED)
        .map(|c| format!("- {}: {}", c.name, c.outcome))
        .collect();
    if total > LISTED {
        lines.push(format!("- … and {} more", total - LISTED));
    }
    if seen.partial {
        lines.push("- … and more that weren't read".into());
    }
    format!(
        "the checks of {}#{} ({}) at its head commit {}{moved} {}: {summary}.\n{}",
        pull.repo,
        pull.number,
        seen.url,
        seen.head,
        verdict.word(seen),
        lines.join("\n")
    )
}

/// Applies to a wait what was `seen` of its pull request by a read that started at `read_at`: the head it follows, when
/// all its checks were first seen passed, and, once they've come out, the wait's end with its notice. All passing
/// fires it only once they still do [`SETTLE`] after they were first seen to. That's worked out from the wait as last
/// applied, again if another read was applied meanwhile. `None` while they haven't come out, once the wait ended
/// otherwise, or when a read that started later was applied first.
pub async fn settle(
    db: &PgPool,
    wait: &WaitRow,
    seen: &Seen,
    read_at: DateTime<Utc>,
) -> sqlx::Result<Option<WaitRow>> {
    let mut wait = wait.clone();
    loop {
        let Some(pull) = wait.pull() else {
            return Ok(None);
        };
        let (pull, verdict, next_at) = transition(wait.id, pull, seen, read_at);
        let applied =
            waits::observe_pull(db, wait.id, read_at, wait.pull_read_at, &pull, next_at).await?;
        let Some(applied) = applied else {
            match waits::get_open(db, wait.id).await? {
                Some(now) if now.pull_read_at.is_none_or(|at| at <= read_at) => {
                    wait = now;
                    continue;
                }
                _ => return Ok(None),
            }
        };
        let Some(verdict) = verdict else {
            return Ok(None);
        };
        let fired = json!({
            "pull": sloppod_github::names::pull_ref(&pull.repo, pull.number),
            "head": seen.head,
            "outcome": verdict.word(seen),
            "checks": seen.checks.iter().map(|c| json!({"name": c.name, "outcome": c.outcome})).collect::<Vec<_>>(),
        });
        let notice = format!(
            "sloppod: your wait {} (\"{}\") fired: {}\n{OVER}",
            applied.id,
            applied.reason,
            outcome(&pull, seen, verdict)
        );
        return waits::end_pull(db, wait.id, read_at, &fired, &notice).await;
    }
}

/// What a read that started at `read_at` and `seen` makes of a wait's pull request: what it follows then, whether that
/// fires the wait, and, while all passing settles, when to read it next.
fn transition(
    id: uuid::Uuid,
    mut pull: WaitPull,
    seen: &Seen,
    read_at: DateTime<Utc>,
) -> (WaitPull, Option<Verdict>, Option<DateTime<Utc>>) {
    if pull.head.as_deref() != Some(seen.head.as_str()) {
        tracing::info!(wait = %id, head = %seen.head, "a waiting pull request's head moved");
        pull.head = Some(seen.head.clone());
        pull.passed_at = None;
    }
    let mut verdict = verdict(seen, &pull.checks);
    let mut next_at = None;
    if verdict == Some(Verdict::Passed) {
        // Other checks passed than when all were first seen passed (another workflow's, or a re-run): it starts over.
        let checks = passed_checks(seen);
        if pull.passed_checks.as_deref() != Some(checks.as_str()) {
            pull.passed_at = None;
            pull.passed_checks = Some(checks);
        }
        let since = pull
            .passed_at
            .as_deref()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc));
        match since {
            Some(since) if read_at - since >= SETTLE => {}
            Some(since) => {
                verdict = None;
                next_at = Some(since + SETTLE);
            }
            None => {
                verdict = None;
                pull.passed_at = Some(read_at.to_rfc3339());
                next_at = Some(read_at + SETTLE);
            }
        }
    } else {
        // A check that appeared, or ran again, since: they have to pass again.
        pull.passed_at = None;
        pull.passed_checks = None;
    }
    (pull, verdict, next_at)
}

/// Which checks have passed, as a digest of each one's run or status: another check, or one run again, changes it.
fn passed_checks(seen: &Seen) -> String {
    use sha2::{Digest, Sha256};
    let mut ids: Vec<String> = seen
        .checks
        .iter()
        .map(|c| format!("{}\n{}\n{}", c.name, c.id, c.outcome))
        .collect();
    ids.sort();
    let digest = Sha256::digest(ids.join("\n\n").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads a wait's pull request again and follows it, telling its session if that fired the wait; not while its
/// session no longer holds a grant for the repository, which leaves the wait to its timer.
async fn reread(state: &AppState, wait: &WaitRow) {
    let Some(pull) = wait.pull() else {
        return;
    };
    let session = match db::get_session(&state.db, wait.session_id).await {
        Ok(Some(session)) if session.context().repos().any(|r| same_repo(r, &pull.repo)) => session,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!(wait = %wait.id, error = %e, "reading the session of a wait");
            return;
        }
    };
    let read_at = match waits::clock(&state.db).await {
        Ok(at) => at,
        Err(e) => {
            tracing::warn!(wait = %wait.id, error = %e, "reading the database's clock");
            return;
        }
    };
    let seen = match read(state, &session, &pull).await {
        Ok(seen) => seen,
        Err(e) => {
            tracing::warn!(wait = %wait.id, error = %e, "reading a waiting pull request's checks; trying again later");
            return;
        }
    };
    // A draining replica leaves the wait to another's reading (ADR 38).
    let Some(_ending) = super::ending(&state.hub, state.replica) else {
        return;
    };
    match settle(&state.db, wait, &seen, read_at).await {
        Ok(Some(ended)) => super::fired(state, &ended).await,
        Ok(None) => {}
        Err(e) => tracing::warn!(wait = %wait.id, error = %e, "following a waiting pull request"),
    }
}

/// Reads the pull requests of the waits that are due, every [`TICK`], a few at once: apart from the timers' loop, so
/// a slow GitHub holds up neither timers nor notices.
pub async fn run(state: AppState) {
    let mut every = tokio::time::interval(TICK);
    loop {
        every.tick().await;
        let due = match waits::take_due_pulls(&state.db, Utc::now(), EVERY, PER_TICK).await {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!(error = %e, "taking the waiting pull requests due to be read");
                continue;
            }
        };
        futures::stream::iter(due)
            .for_each_concurrent(CONCURRENCY, |wait| {
                let state = &state;
                async move { reread(state, &wait).await }
            })
            .await;
    }
}

/// What a delivery says may have changed of pull requests' checks: the pull requests it names and the commits it's on.
/// `None` for a delivery that changes none: another event, a check that didn't finish, a status still pending.
pub fn touches(kind: &str, payload: &Value) -> Option<(Vec<u64>, Vec<String>)> {
    let action = payload["action"].as_str();
    let (object, numbers) = match kind {
        // A Forgejo's push to a pull request is `synchronized`.
        "pull_request"
            if matches!(
                action,
                Some("synchronize" | "synchronized" | "closed" | "reopened")
            ) =>
        {
            return Some((
                payload["pull_request"]["number"]
                    .as_u64()
                    .into_iter()
                    .collect(),
                Vec::new(),
            ));
        }
        "status" if payload["state"].as_str() != Some("pending") => {
            return Some((
                Vec::new(),
                payload["sha"]
                    .as_str()
                    .map(str::to_ascii_lowercase)
                    .into_iter()
                    .collect(),
            ));
        }
        kind if crate::webhooks::run_finished(kind) => {
            let run = &payload["run"];
            // A run for a pull request is on its head, named by its number.
            return Some((
                run["prettyref"]
                    .as_str()
                    .and_then(|r| r.strip_prefix('#'))
                    .and_then(|n| n.parse().ok())
                    .into_iter()
                    .collect(),
                run["commit_sha"]
                    .as_str()
                    .map(str::to_ascii_lowercase)
                    .into_iter()
                    .collect(),
            ));
        }
        "check_suite" | "check_run" | "workflow_run" if action == Some("completed") => {
            let object = &payload[kind];
            (object, &object["pull_requests"])
        }
        _ => return None,
    };
    let numbers = numbers
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["number"].as_u64())
        .collect();
    let shas = object["head_sha"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .into_iter()
        .collect();
    Some((numbers, shas))
}

/// Reads again the pull requests of the waits a delivery may fire: on its repository, of sessions owned by whoever's
/// GitHub App or Forgejo signed it, named by it or on the commit it's about.
pub async fn delivered(state: &AppState, delivery: &Delivery) {
    for wait in touched(&state.db, delivery).await {
        reread(state, &wait).await;
    }
}

async fn touched(db: &PgPool, delivery: &Delivery) -> Vec<WaitRow> {
    let Some((numbers, shas)) = touches(&delivery.kind, &delivery.payload) else {
        return Vec::new();
    };
    let Some(repo) = delivery.repo.as_deref() else {
        return Vec::new();
    };
    let waits = match waits::on_pulls(db, &delivery.owners, repo).await {
        Ok(waits) => waits,
        Err(e) => {
            tracing::warn!(error = %e, "listing the waits on pull requests a GitHub delivery may fire");
            return Vec::new();
        }
    };
    waits
        .into_iter()
        .filter(|w| {
            w.pull().is_some_and(|p| {
                numbers.contains(&p.number) || p.head.as_ref().is_some_and(|h| shas.contains(h))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
