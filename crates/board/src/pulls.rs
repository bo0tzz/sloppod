//! The runtime watches the pull requests it opened and tells their sessions what changed (#107): checks failing or
//! passing again, conflicts with the base, reviews, and the pull request being merged or closed. Agents read the
//! details themselves; the runtime only tells them when to look, which they otherwise had to poll for.
//!
//! One task checks, one pull request at a time, and is the only writer of what was last seen, kept in the database so
//! a restart neither repeats nor misses a change. It checks a pull request at GitHub's delivery about it (#204), and
//! polls it every minute, or every five once its repository's deliveries arrive.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sloppod_contracts::forge::{CheckState, Forge, PullState, PullStatus, ReviewState, is_hosted};
use std::sync::Arc;
use tracing::Instrument;
use uuid::Uuid;

use sloppod_db::claims::{self, kinds};
use sloppod_db::db;
use sloppod_db::notices::{Receipt, fingerprint};
use sloppod_db::outbox;
pub use sloppod_github::names::{TELL_THE_USER, pull_ref, pull_url};
use sloppod_state::AppState;
use sloppod_state::webhooks::Hints;

pub const POLL: Duration = Duration::from_secs(60);

/// What a pull request looked like when last polled. Checks and mergeability keep their last settled value, so
/// a re-run or a recomputation in progress isn't a change.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    /// `MERGEABLE` or `CONFLICTING`; GitHub's `UNKNOWN` while it works it out doesn't replace either.
    pub mergeable: String,
    /// The last settled check state: `SUCCESS`, `FAILURE` or `ERROR`.
    pub checks: String,
    /// The commit the settled checks ran on; empty in what was seen before it was kept.
    #[serde(default)]
    pub checked: String,
    /// The checks that failed, when they did.
    pub failing: Vec<String>,
    /// Reviews and comments, together.
    pub feedback: u64,
    /// GitHub's `mergeStateStatus`: `CLEAN`, `BLOCKED`, `BEHIND`, `DIRTY`, `UNSTABLE`, `HAS_HOOKS`; its `UNKNOWN` while
    /// it works it out doesn't replace one known for the same head commit, so it stays `UNKNOWN` only until GitHub knows.
    #[serde(default)]
    pub merge_state: String,
    /// Whether it's a draft.
    #[serde(default)]
    pub draft: bool,
    /// The head commit.
    #[serde(default)]
    pub head: String,
    /// Whether any check or status has reported on the head commit, finished or not.
    #[serde(default)]
    pub has_checks: bool,
    /// Whether the head commit has more checks and statuses than were read, so their activity isn't all known.
    #[serde(default)]
    pub partial: bool,
    /// Whether a check run on the head commit is in progress: activity for as long as it runs, since GitHub says so
    /// itself and self-hosted runners and other apps' checks may run for days.
    #[serde(default)]
    pub running: bool,
    /// When the latest pending status on the head commit was set, if one is: activity up to [`PENDING_AT_MOST`], since
    /// nothing ends a status that its integration never finishes.
    #[serde(default)]
    pub pending_since: Option<DateTime<Utc>>,
    /// GitHub's `reviewDecision`: `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, or empty where no review is required.
    #[serde(default)]
    pub review: String,
    /// The last activity on it: a push, comment or review (its `updatedAt`), or a check suite, run or status on its
    /// head commit starting or finishing.
    #[serde(default)]
    pub active_at: Option<DateTime<Utc>>,
    /// The merge states its session was told it's stuck in at its head commit, so each is told once per head.
    #[serde(default)]
    pub stuck: Vec<String>,
    /// The session whose watch [`Seen::stuck`] was told to: another session's watch taking the pull request over is told
    /// afresh.
    #[serde(default)]
    pub stuck_watcher: Option<Uuid>,
    /// The owner's highlight of it being stuck, made because its session was archived: the owner is shown the state
    /// it's stuck in now, so there's one at a time, taken back once that isn't so.
    #[serde(default)]
    pub owner_highlight: Option<OwnerHighlight>,
}

/// A highlight the owner was given of a watched pull request being stuck, and the head commit and merge state it says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnerHighlight {
    pub id: Uuid,
    /// The session it's on, where it's taken back.
    pub on: Uuid,
    /// The session whose watch it was made for: another session's watch taking the pull request over makes it stale.
    pub watcher: Uuid,
    pub head: String,
    pub state: String,
}

impl OwnerHighlight {
    /// Whether it says what `now` is, for `watcher`'s watch.
    fn says(&self, now: &Seen, watcher: Uuid) -> bool {
        self.watcher == watcher && self.head == now.head && self.state == now.merge_state
    }
}

/// What the ordinary notices ([`changes`]) are told from, for their receipt: [`Seen`]'s fields as it had them before
/// it grew the others, in the same order, so a receipt from before the upgrade is the same after it.
#[derive(Serialize)]
struct ToldFrom<'a> {
    state: &'a str,
    mergeable: &'a str,
    checks: &'a str,
    checked: &'a str,
    failing: &'a [String],
    feedback: u64,
}

impl Seen {
    fn told_from(&self) -> ToldFrom<'_> {
        ToldFrom {
            state: &self.state,
            mergeable: &self.mergeable,
            checks: &self.checks,
            checked: &self.checked,
            failing: &self.failing,
            feedback: self.feedback,
        }
    }
}

const STATUS: &str = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { \
    pullRequest(number: $number) { state mergeable mergeStateStatus reviewDecision isDraft updatedAt headRefName baseRefName \
    reviews { totalCount } comments { totalCount } \
    reviewThreads(first: 100) { totalCount nodes { comments { totalCount } } } commits(last: 1) { nodes { commit { oid \
    statusCheckRollup { state \
    contexts(first: 100) { totalCount nodes { __typename ... on CheckRun { name status conclusion startedAt completedAt } \
    ... on StatusContext { context state createdAt } } } } } } } } } }";

/// What GitHub says of a pull request now, on top of what was seen before.
fn observe(previous: Option<&Seen>, pull: &Value) -> Seen {
    let previous = previous.cloned().unwrap_or_default();
    let mergeable = match pull["mergeable"].as_str() {
        Some(m @ ("MERGEABLE" | "CONFLICTING")) => m.to_owned(),
        _ => previous.mergeable.clone(),
    };
    let rollup = &pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
    let commit = pull["commits"]["nodes"][0]["commit"]["oid"]
        .as_str()
        .unwrap_or_default();
    let (checks, checked, failing) = match rollup["state"].as_str() {
        Some(state @ ("SUCCESS" | "FAILURE" | "ERROR")) => {
            let failing = rollup["contexts"]["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|check| match check["__typename"].as_str() {
                    Some("CheckRun") => matches!(
                        check["conclusion"].as_str(),
                        Some(
                            "FAILURE"
                                | "TIMED_OUT"
                                | "CANCELLED"
                                | "STARTUP_FAILURE"
                                | "ACTION_REQUIRED"
                        )
                    )
                    .then(|| check["name"].as_str().unwrap_or("?").to_owned()),
                    _ => matches!(check["state"].as_str(), Some("FAILURE" | "ERROR"))
                        .then(|| check["context"].as_str().unwrap_or("?").to_owned()),
                })
                .collect();
            (state.to_owned(), commit.to_owned(), failing)
        }
        // Pending or expected: not settled yet.
        _ => (
            previous.checks.clone(),
            previous.checked.clone(),
            previous.failing.clone(),
        ),
    };
    let merge_state = match pull["mergeStateStatus"].as_str() {
        Some("UNKNOWN") | None if previous.head == commit && !previous.merge_state.is_empty() => {
            previous.merge_state.clone()
        }
        Some(state) => state.to_owned(),
        None => String::new(),
    };
    let contexts = rollup["contexts"]["totalCount"].as_u64().unwrap_or(0);
    let read = rollup["contexts"]["nodes"]
        .as_array()
        .map_or(0, |nodes| nodes.len() as u64);
    let count = |field: &str| pull[field]["totalCount"].as_u64().unwrap_or(0);
    Seen {
        state: pull["state"].as_str().unwrap_or("OPEN").to_owned(),
        mergeable,
        checks,
        checked,
        failing,
        // A reply in an existing thread adds a comment to it, not a thread.
        feedback: count("reviews")
            + count("comments")
            + pull["reviewThreads"]["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|thread| thread["comments"]["totalCount"].as_u64().unwrap_or(0))
                .sum::<u64>(),
        merge_state,
        draft: pull["isDraft"].as_bool().unwrap_or(false),
        head: commit.to_owned(),
        has_checks: contexts > 0,
        partial: contexts > read,
        running: contexts_of(rollup).any(|check| {
            check["__typename"].as_str() == Some("CheckRun")
                && check["status"].as_str() == Some("IN_PROGRESS")
        }),
        pending_since: pending_since(rollup),
        review: pull["reviewDecision"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        active_at: last_activity(pull).or(previous.active_at),
        // Told afresh for a new head.
        stuck: if previous.head == commit {
            previous.stuck
        } else {
            Vec::new()
        },
        stuck_watcher: previous.stuck_watcher,
        owner_highlight: previous.owner_highlight,
    }
}

fn failed(checks: &str) -> bool {
    matches!(checks, "FAILURE" | "ERROR")
}

/// How a pull request's checks settled since it was last seen, if they did: `passed`, `failed`, or `flaky` for
/// passing on the commit they had failed on. A re-run that ends as the last one did isn't told apart from no run.
fn settled(before: Option<&Seen>, now: &Seen) -> Option<&'static str> {
    let before = before.cloned().unwrap_or_default();
    let same_commit = now.checked == before.checked;
    // Seen before the commit was kept: the same checks are those it saw.
    let unchanged = now.checks == before.checks && (same_commit || before.checked.is_empty());
    if now.checks.is_empty() || unchanged {
        return None;
    }
    Some(if failed(&now.checks) {
        "failed"
    } else if same_commit && failed(&before.checks) {
        "flaky"
    } else {
        "passed"
    })
}

/// How long a pending status counts as activity at most: one its integration never finished would otherwise hold a
/// stuck pull request off for ever. 6 hours is when GitHub ends a job on its own runners, the longest CI usually runs.
const PENDING_AT_MOST: chrono::Duration = chrono::Duration::hours(6);

/// The checks and statuses `rollup` lists.
fn contexts_of(rollup: &Value) -> impl Iterator<Item = &Value> {
    rollup["contexts"]["nodes"].as_array().into_iter().flatten()
}

/// When the latest pending status in `rollup` was set.
fn pending_since(rollup: &Value) -> Option<DateTime<Utc>> {
    contexts_of(rollup)
        .filter(|check| {
            check["__typename"].as_str() == Some("StatusContext")
                && check["state"].as_str() == Some("PENDING")
        })
        .filter_map(|check| check["createdAt"].as_str())
        .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .max()
}

/// The latest time anything happened on a pull request that GitHub's answer shows: its `updatedAt` (pushes, comments,
/// reviews), and its head commit's check runs starting or finishing and statuses being set. Not its check suites:
/// reading them needs the App's Checks permission, which sloppod doesn't ask for, and a failed read stops the watch.
fn last_activity(pull: &Value) -> Option<DateTime<Utc>> {
    let checks = pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|check| {
            [
                &check["startedAt"],
                &check["completedAt"],
                &check["createdAt"],
            ]
        });
    std::iter::once(&pull["updatedAt"])
        .chain(checks)
        .filter_map(|at| at.as_str())
        .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .max()
}

/// Whether an open pull request is stuck at `at` (#706): not in a state to merge, and nothing has happened on it for
/// `after`. `BLOCKED` is also what it is while its checks run or a required review is missing, which is why the time
/// since anything happened counts, and a check run starting is activity. A `CLEAN` one waits on someone to merge it
/// (or on auto-merge, which merges it), and a draft isn't meant to merge yet.
fn is_stuck(now: &Seen, at: DateTime<Utc>, after: chrono::Duration) -> bool {
    now.state == "OPEN"
        && !now.draft
        && matches!(
            now.merge_state.as_str(),
            "BLOCKED" | "BEHIND" | "DIRTY" | "UNSTABLE" | "UNKNOWN"
        )
        // With checks it didn't read, the latest of them may be recent.
        && !now.partial
        && !now.running
        && now
            .pending_since
            .is_none_or(|since| at - since >= PENDING_AT_MOST)
        && now.active_at.is_some_and(|active| at - active >= after)
}

/// What a stuck pull request's notice says: its state, and what likely unsticks it.
fn stuck_text(repo: &str, number: u64, now: &Seen, after: chrono::Duration) -> String {
    let pull = pull_ref(repo, number);
    let quiet = humanize(after);
    let state = &now.merge_state;
    let what = match state.as_str() {
        "BLOCKED" if matches!(now.review.as_str(), "REVIEW_REQUIRED" | "CHANGES_REQUESTED") => format!(
            "it needs an approving review (GitHub's review decision is {}), which a push doesn't give it: see \
             `gh pr view {number} --repo {repo} --comments`, address what reviewers asked for, or tell the user it \
             waits on a review",
            now.review
        ),
        "BLOCKED" if !now.has_checks => format!(
            "no checks have started on its head commit. First see whether a workflow in `.github/workflows` should \
             run: on `pull_request` (with `synchronize`), for its base branch, and with path filters its changes \
             match. If one should, it likely never started, and a push to its branch, even an empty commit \
             (`git commit --allow-empty -m 'Run CI'`), starts it; if none would (an empty commit keeps the same \
             changes, so a path filter still skips it), see what the base branch requires with \
             `gh pr view {number} --repo {repo}`"
        ),
        "BLOCKED" => format!(
            "a required check or review is likely missing or still pending; see `gh pr checks {number} --repo {repo}` \
             and `gh pr view {number} --repo {repo}`, and push a commit to re-run checks that never finished"
        ),
        "DIRTY" => "it conflicts with its base: merge the base into it, or rebase, and push".to_owned(),
        "BEHIND" => "its branch is behind its base, which must be merged in first: merge the base into it and push"
            .to_owned(),
        "UNSTABLE" => format!(
            "a check failed: see them with `gh pr checks {number} --repo {repo}` and the logs with \
             `gh run view <run> --repo {repo} --log-failed`"
        ),
        _ => format!(
            "GitHub can't say whether it can merge; see `gh pr view {number} --repo {repo}`, and push a commit to have \
             it look again"
        ),
    };
    format!(
        "{pull} looks stuck: it's open and {state}, and nothing has happened on it for {quiet}; {what}."
    )
}

/// A period as a person says it: `1h`, `90m`, `2d`.
fn humanize(period: chrono::Duration) -> String {
    let minutes = period.num_minutes();
    if minutes > 0 && minutes % (24 * 60) == 0 {
        format!("{}d", minutes / (24 * 60))
    } else if minutes > 0 && minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{}s", period.num_seconds())
    }
}

/// Whether `now` is stuck and wasn't told so at its head commit and state yet; if so, marks it told and returns the
/// notice's text.
fn newly_stuck(
    repo: &str,
    number: u64,
    now: &mut Seen,
    at: DateTime<Utc>,
    after: Option<chrono::Duration>,
    watcher: Uuid,
) -> Option<String> {
    let after = after?;
    if !is_stuck(now, at, after) {
        return None;
    }
    // Told to another session's watch, before this one took the pull request over: not to this one.
    if now.stuck_watcher != Some(watcher) {
        now.stuck.clear();
        now.stuck_watcher = Some(watcher);
    }
    if now.stuck.contains(&now.merge_state) {
        return None;
    }
    now.stuck.push(now.merge_state.clone());
    Some(stuck_text(repo, number, now, after))
}

/// A change in a pull request to tell its session of.
#[derive(Debug, PartialEq)]
struct Change {
    text: String,
    /// Whether it asks the agent to act (#539): a parked session is woken for one that does, and only told of one
    /// that's information only, e.g. a merge, the next time it's up.
    act: bool,
}

impl Change {
    fn act(text: String) -> Self {
        Self { text, act: true }
    }

    fn info(text: String) -> Self {
        Self { text, act: false }
    }
}

/// What to tell the session about pull request `number` going from `before` to `now`. At the first sight of it,
/// what's already wrong is news too (it conflicts, its checks failed, it's already merged or closed); its reviews and
/// comments so far aren't.
fn changes(repo: &str, number: u64, before: Option<&Seen>, now: &Seen) -> Vec<Change> {
    let first = before.is_none();
    let before = before.cloned().unwrap_or_default();
    let pull = pull_ref(repo, number);
    let mut changes = Vec::new();
    match now.state.as_str() {
        "MERGED" if before.state != "MERGED" => {
            changes.push(Change::info(format!("{pull} was merged.")))
        }
        "CLOSED" if before.state != "CLOSED" => changes.push(Change::act(format!(
            "{pull} was closed without being merged."
        ))),
        _ => {}
    }
    if now.state == "OPEN" {
        // Failing again on a new commit is news too: the push was meant to fix them, or to re-run them.
        if settled(Some(&before), now) == Some("failed") {
            let which = if now.failing.is_empty() {
                String::new()
            } else {
                format!(" ({})", now.failing.join(", "))
            };
            changes.push(Change::act(format!(
                "{pull}'s checks failed{which}; see them with `gh pr checks {number} --repo {repo}` and the logs \
                 with `gh run view <run> --repo {repo} --log-failed`. If a failure isn't your change's (a flaky \
                 check), re-run it with `gh run rerun <run> --repo {repo} --failed` rather than pushing."
            )));
        } else if now.checks == "SUCCESS" && failed(&before.checks) {
            changes.push(Change::info(format!("{pull}'s checks pass again.")));
        }
        if now.mergeable == "CONFLICTING" && before.mergeable != "CONFLICTING" {
            changes.push(Change::act(format!(
                "{pull} conflicts with its base branch; merge the base into it, or rebase, and push."
            )));
        }
        if !first && now.feedback > before.feedback {
            changes.push(Change::act(format!(
                "{pull} has new reviews or comments; read them with `gh pr view {number} --repo {repo} --comments`."
            )));
        }
    }
    changes
}

/// What to tell the session whose merge finished the last part of an item that now waits only on its issues: the
/// sessions on its parts each did a step of the issue, so none closed it, and nothing else will.
fn last_part(waiting: &sloppod_work::follow::WaitingOnIssues) -> Change {
    let them = if waiting.issues.len() == 1 {
        "it"
    } else {
        "them"
    };
    Change::act(format!(
        "That finished the last part of the work item \"{}\" ({}), which now waits only on {}: if the work covers \
         {them}, close {them} with `propose_issue_updates`, saying what did; otherwise add what's left as a part of \
         the item.",
        waiting.title,
        waiting.item,
        waiting.issues.join(", ")
    ))
}

pub async fn run(state: AppState) {
    let mut every = tokio::time::interval(POLL);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut deliveries = state.github_events.listen();
    let mut failures = Failures::default();
    let mut checked = HashMap::new();
    loop {
        let hints = tokio::select! {
            _ = every.tick() => None,
            first = deliveries.first() => Some(deliveries.gather(first).await),
        };
        poll(&state, &mut failures, &mut checked, hints.as_ref()).await;
    }
}

/// How many polls of each pull request have failed in a row.
#[derive(Default)]
struct Failures(HashMap<(String, i64), u32>);

/// After how many failed polls in a row it's worth a warning, and then how often again: one failure is usually
/// GitHub being briefly unavailable, but a pull request that's never read again is never told about (#377).
const WARN_AFTER: u32 = 3;
const WARN_EVERY: u32 = 30;

impl Failures {
    /// Counts a failed poll, and says whether to warn about it.
    fn failed(&mut self, repo: &str, number: i64) -> bool {
        let count = self.0.entry((repo.to_owned(), number)).or_default();
        *count += 1;
        *count == WARN_AFTER
            || (*count > WARN_AFTER && (*count - WARN_AFTER).is_multiple_of(WARN_EVERY))
    }

    /// A poll that worked; says how many had failed before it, if any had been warned about.
    fn worked(&mut self, repo: &str, number: i64) -> Option<u32> {
        self.0
            .remove(&(repo.to_owned(), number))
            .filter(|count| *count >= WARN_AFTER)
    }
}

/// Takes back the owner's highlights of stuck pull requests that nothing watches any more (#706), since no check will:
/// the watch's last session was deleted or stopped. Done under the pull request's watch claim, and only if, as it's
/// done, still nothing watches it and its highlight is still the one read, so a watch that started meanwhile and made
/// its own isn't undone (ADR 38).
async fn retract_unwatched(state: &AppState) -> anyhow::Result<()> {
    for (repo, number, shown) in db::unwatched_owner_highlights(&state.db).await? {
        let shown: OwnerHighlight = serde_json::from_value(shown)?;
        let key = format!("{repo}#{number}");
        // Claimed work, which a stopping replica waits for before its claims go (ADR 38, "Deploys").
        let Some(_working) = claims::working(state.replica) else {
            return Ok(());
        };
        let taken = claims::take(
            &state.db,
            kinds::PULL_WATCH,
            std::slice::from_ref(&key),
            state.replica,
        )
        .await?;
        let Some(claim) = taken.get(&key).copied() else {
            continue;
        };
        let retracted = retract_unwatched_one(state, &repo, number, &shown, &key, claim).await;
        claims::release(&state.db, kinds::PULL_WATCH, &key, claim).await?;
        if let Some(row) = retracted? {
            state.hub.broadcast_highlight(&row.to_api());
        }
    }
    Ok(())
}

async fn retract_unwatched_one(
    state: &AppState,
    repo: &str,
    number: i64,
    shown: &OwnerHighlight,
    key: &str,
    claim: i64,
) -> anyhow::Result<Option<db::HighlightRow>> {
    let mut tx = state.db.begin().await?;
    if !claims::holds(&mut tx, kinds::PULL_WATCH, key, claim).await?
        || !db::forget_unwatched_owner_highlight(&mut *tx, repo, number, shown.id).await?
    {
        return Ok(None);
    }
    let why = "nothing watches the pull request any more";
    let row = db::retract_open_highlight(&mut *tx, shown.on, shown.id, why).await?;
    tx.commit().await?;
    Ok(row)
}

async fn poll(
    state: &AppState,
    failures: &mut Failures,
    checked: &mut HashMap<(String, i64), Instant>,
    hints: Option<&Hints>,
) {
    let watched = match db::watched_pulls(&state.db).await {
        Ok(watched) => watched,
        Err(e) => {
            tracing::warn!(error = %e, "listing the pull requests to watch");
            return;
        }
    };
    if let Err(e) = retract_unwatched(state).await {
        tracing::warn!(error = ?e, "taking back highlights of pull requests nothing watches");
    }
    checked.retain(|(repo, number), _| {
        watched
            .iter()
            .any(|pull| pull.repo == *repo && pull.number == *number)
    });
    // One watch per pull request: of two proposals that came to the same one, the later's, listed first.
    let mut due = Vec::new();
    let mut keys = HashSet::new();
    for pull in watched {
        if !keys.insert(watch_key(&pull)) {
            continue;
        }
        let key = (pull.repo.clone(), pull.number);
        if !state.github_events.due(
            hints,
            &pull.repo,
            Some(pull.number as u64),
            checked.get(&key).copied(),
            POLL,
        ) {
            continue;
        }
        checked.insert(key, Instant::now());
        due.push(pull);
    }
    // Each claimed, and what was last seen of it read again under its claim, so another replica watching too checks
    // others, and neither tells a change the other already told (ADR 38).
    let list = |only: Option<String>| {
        let due = &due;
        async move { current(&state.db, due, only).await }
    };
    let failures = std::sync::Mutex::new(failures);
    let (db, replica) = (&state.db, state.replica);
    claims::each_claimed(db, replica, kinds::PULL_WATCH, list, watch_key, |pull, claim| {
        let failures = &failures;
        async move {
            let span = sloppod_github::acting_span(&pull.session_id.to_string(), None);
            let checked = check(state, &pull, claim).instrument(span).await;
            let mut failures = failures.lock().unwrap();
            match checked {
                Ok(()) => {
                    if let Some(count) = failures.worked(&pull.repo, pull.number) {
                        tracing::info!(repo = %pull.repo, number = pull.number, failed = count, "checking a pull request works again");
                    }
                }
                Err(e) if failures.failed(&pull.repo, pull.number) => {
                    tracing::warn!(repo = %pull.repo, number = pull.number, error = %e, "checking a pull request keeps failing; its session isn't told what changes")
                }
                Err(e) => {
                    tracing::debug!(repo = %pull.repo, number = pull.number, error = %e, "checking a pull request")
                }
            }
        }
    })
    .await;
}

/// What a watched pull request's claim is under.
fn watch_key(pull: &db::WatchedPull) -> String {
    format!("{}#{}", pull.repo, pull.number)
}

/// A change a watched pull request's worker is about to tell, kept (`outbox`) until what was seen is saved: `observed`
/// is what it saw, which the next change is told from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct KeptChange {
    text: String,
    act: bool,
    /// Its receipt's notice, in hex ([`change_notice`]).
    notice: String,
    observed: Seen,
}

/// Tells a kept change once (ADR 38); fails when the session's queue didn't keep it, which leaves it kept for the next
/// check to tell.
async fn tell_change(
    state: &AppState,
    session: Uuid,
    claim: i64,
    change: &KeptChange,
) -> anyhow::Result<()> {
    let notice = u64::from_str_radix(&change.notice, 16).context("a kept change's notice")?;
    let receipt = Receipt::claimed(kinds::PULL_WATCH, claim, notice);
    let text = change.text.clone();
    let queued = if change.act {
        state
            .hub
            .notify_own_work_once(session, text, &receipt)
            .await
    } else {
        state.hub.notify_info_once(session, text, &receipt).await
    };
    if !queued {
        anyhow::bail!("its session's queue didn't keep what changed; told at the next check");
    }
    Ok(())
}

/// What a watched pull request's change is told from: what a worker that kept a change for the session it's for now saw
/// ([`KeptChange`]), so that change isn't told again alongside the next; otherwise what was saved. A change kept for
/// another session, which the watch was for before, doesn't count: this one wasn't told it.
fn told_from<'a>(
    kept: Option<&'a (Uuid, KeptChange)>,
    session: Uuid,
    before: Option<&'a Seen>,
) -> Option<&'a Seen> {
    match kept {
        Some((kept_for, change)) if *kept_for == session => Some(&change.observed),
        _ => before,
    }
}

/// The notice of what changed on a watched pull request, from what was told `before` (seen by the time of the
/// observation saved at `observed_at`) to what's seen `now`: the same for that change however many workers tell it
/// from the same saved observation, and new once another is saved, so the same change coming round again later is told
/// again. Only what the ordinary notices are told from counts: activity alone (`active_at`) moving between two tries
/// isn't a new change.
fn change_notice(pull: &db::WatchedPull, before: Option<&Seen>, now: &Seen) -> anyhow::Result<u64> {
    let since = pull
        .observed_at
        .map(|at| at.to_rfc3339())
        .unwrap_or_default();
    let before = serde_json::to_string(&before.map(Seen::told_from))?;
    let now = serde_json::to_string(&now.told_from())?;
    Ok(fingerprint(&[&watch_key(pull), &since, &before, &now]))
}

/// The receipt of [`change_notice`], under `claim`.
#[cfg(test)]
fn change_receipt(
    pull: &db::WatchedPull,
    claim: i64,
    before: Option<&Seen>,
    now: &Seen,
) -> anyhow::Result<Receipt> {
    Ok(Receipt::claimed(
        kinds::PULL_WATCH,
        claim,
        change_notice(pull, before, now)?,
    ))
}

/// The receipt of a watched pull request being told stuck, under `claim`: the same for its head commit and merge state
/// however much else changed, since each is told once (#706).
fn stuck_receipt(pull: &db::WatchedPull, claim: i64, now: &Seen) -> Receipt {
    let notice = fingerprint(&[&watch_key(pull), "stuck", &now.head, &now.merge_state]);
    Receipt::claimed(kinds::PULL_WATCH, claim, notice)
}

/// The watches of `due` as [`claims::each_claimed`] lists them: all of them, or only the one `only` names with what
/// was last seen of it read again, and none if it isn't open any more.
async fn current(
    db: &sqlx::PgPool,
    due: &[db::WatchedPull],
    only: Option<String>,
) -> anyhow::Result<Vec<db::WatchedPull>> {
    let Some(only) = only else {
        return Ok(due.to_vec());
    };
    let Some(mut pull) = due.iter().find(|pull| watch_key(pull) == only).cloned() else {
        return Ok(Vec::new());
    };
    let observed = db::pull_watch_observed(db, &pull.repo, pull.number).await?;
    (pull.observed, pull.observed_at) = observed.unzip();
    let open = pull
        .observed
        .as_ref()
        .is_none_or(|seen| seen["state"].as_str().is_none_or(|state| state == "OPEN"));
    Ok(if open { vec![pull] } else { Vec::new() })
}

/// What the owner's highlight is to do with what's seen `now`, as `(make, retract)`: it says the state the pull request
/// is stuck in now, one at a time, so a highlight that doesn't say that (it isn't stuck, or is stuck at another head or
/// in another state, or was made for another session's watch) is taken back, and one is offered for the state it's stuck
/// in if none says it yet. Whether its session is archived is decided as it's saved ([`save`]).
fn owner_plan(
    repo: &str,
    number: u64,
    now: &Seen,
    at: DateTime<Utc>,
    after: Option<chrono::Duration>,
    watcher: Uuid,
) -> (Option<String>, bool) {
    let stuck_now = after.is_some_and(|after| is_stuck(now, at, after));
    let current = stuck_now
        && now
            .owner_highlight
            .as_ref()
            .is_some_and(|shown| shown.says(now, watcher));
    let make = after
        .filter(|_| stuck_now && !current)
        .map(|after| stuck_text(repo, number, now, after));
    (make, now.owner_highlight.is_some() && !current)
}

/// What the owner of a watched pull request's session is to hear of it being stuck, as what was seen is saved (#706).
#[derive(Default)]
struct OwnerAlert<'a> {
    /// The session the highlights go on: the root of the watching session's tree, since only a session the user talks
    /// to has highlights (ADR 4), and sub-sessions' news reaches them through their parent.
    on: Uuid,
    /// A stuck notice for the state it's in now, which no highlight of the owner's says yet, to give them if the session
    /// is archived or being archived by now.
    make: Option<&'a str>,
    /// The owner's highlight doesn't say what the pull request is now (it isn't stuck any more, or in another state or
    /// at another head, or it's merged or closed): it's taken back, if still open.
    retract: bool,
}

/// Saves what was seen of a watched pull request under the claim it was checked under, so a stale worker doesn't set
/// back what a newer one saw; `changed` says whether it differs from what was saved before. The owner's highlight
/// ([`OwnerAlert`]) is made or taken back here, under the claim and with what was seen, so it's made once (ADR 38), and
/// by the archive as it is when it's saved: one that began after the session was told reaches the owner at the next
/// check, whatever became of the news. Returns the highlights made or taken back, to broadcast once committed.
async fn save(
    db: &sqlx::PgPool,
    pull: &db::WatchedPull,
    claim: i64,
    seen: &Seen,
    changed: bool,
    owner: &OwnerAlert<'_>,
) -> anyhow::Result<Vec<db::HighlightRow>> {
    if !changed && owner.make.is_none() && !owner.retract && seen.owner_highlight.is_none() {
        return Ok(Vec::new());
    }
    let mut tx = db.begin().await?;
    if !claims::holds(&mut tx, kinds::PULL_WATCH, &watch_key(pull), claim).await? {
        anyhow::bail!("its claim lapsed before what it saw was saved");
    }
    // What it kept to tell was told, and what was seen since is saved now.
    outbox::clear(&mut tx, kinds::PULL_WATCH, &watch_key(pull)).await?;
    let mut seen = seen.clone();
    let mut rows = Vec::new();
    let archived = (owner.make.is_some() || seen.owner_highlight.is_some())
        && db::archived_for_news(&mut *tx, pull.session_id).await?;
    let make = owner.make.filter(|_| archived);
    let pointed = seen.owner_highlight.clone();
    // Stale, replaced, or its session resumed and was told itself: not before, so one resumed between deciding the
    // notice and saving keeps the highlight until the next check tells it.
    let told =
        seen.stuck_watcher == Some(pull.session_id) && seen.stuck.contains(&seen.merge_state);
    if (owner.retract || make.is_some() || (!archived && told))
        && let Some(old) = seen.owner_highlight.take()
    {
        let why =
            "the pull request isn't stuck as it said any more, or its session is back to act on it";
        rows.extend(db::retract_open_highlight(&mut *tx, old.on, old.id, why).await?);
    }
    if let Some(text) = make {
        let pull_ref = pull_ref(&pull.repo, pull.number as u64);
        let text = format!(
            "The session watching {pull_ref} ({}) is archived, so news doesn't wake it: wake it to have it act, or \
             act yourself. {text}",
            pull.session_id
        );
        let row = db::insert_highlight(&mut *tx, owner.on, &text).await?;
        seen.owner_highlight = Some(OwnerHighlight {
            id: row.id,
            on: owner.on,
            watcher: pull.session_id,
            head: seen.head.clone(),
            state: seen.merge_state.clone(),
        });
        rows.push(row);
    }
    // Saved whenever the pointer moved, even when what it pointed at was seen already and so not taken back.
    if changed || seen.owner_highlight != pointed {
        db::save_pull_watch(
            &mut *tx,
            &pull.repo,
            pull.number,
            pull.session_id,
            &serde_json::to_value(&seen)?,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(rows)
}

/// What the forge a watched pull request is on says of it now, as GitHub answers [`STATUS`], with the forge to read
/// more of it from.
async fn read(
    state: &AppState,
    pull: &db::WatchedPull,
    credential: Option<&str>,
) -> anyhow::Result<(Arc<dyn Forge>, Value)> {
    let number = pull.number as u64;
    if is_hosted(&pull.repo) {
        let forgejo = state
            .credentials
            .forgejo_for(&pull.owner, &pull.repo, credential)
            .await?;
        let (status, comments) = tokio::try_join!(
            forgejo.pull_status(&pull.repo, number),
            forgejo.comments(&pull.repo, number)
        )?;
        return Ok((forgejo, as_github_answers(&status, comments.len() as u64)));
    }
    let app = state.credentials.github_as(&pull.owner, credential).await?;
    let (owner, name) = pull
        .repo
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("not a repository: {}", pull.repo))?;
    let mut response = app
        .graphql(
            &pull.repo,
            STATUS,
            serde_json::json!({"owner": owner, "name": name, "number": pull.number}),
        )
        .await?;
    // An answer without errors but without the pull request either isn't an observation: read as one, it would say it
    // has no reviews or checks.
    let found = response["data"]["repository"]["pullRequest"].take();
    if !found.is_object() {
        anyhow::bail!(
            "GitHub's answer has no pull request: {}",
            response["errors"]
        );
    }
    Ok((app, found))
}

/// A pull request on a Forgejo as GitHub answers [`STATUS`] about one, so it's observed the same way: its state,
/// whether it merges, its head's commit statuses (the newest of each, Forgejo's own CI's among them), and its reviews
/// and comments, counted. A Forgejo says nothing of when it was last active or how it stands to merge, so it's never
/// told stuck (#706).
fn as_github_answers(status: &PullStatus, comments: u64) -> Value {
    let pull = &status.pull;
    let upper = |state: CheckState| match state {
        CheckState::Success => "SUCCESS",
        CheckState::Failure => "FAILURE",
        CheckState::Pending => "PENDING",
    };
    let states: Vec<CheckState> = status.checks.iter().map(|check| check.state).collect();
    let rollup = if states.is_empty() {
        Value::Null
    } else {
        let overall = if states.contains(&CheckState::Failure) {
            CheckState::Failure
        } else if states.contains(&CheckState::Pending) {
            CheckState::Pending
        } else {
            CheckState::Success
        };
        let nodes: Vec<Value> = status
            .checks
            .iter()
            .map(|check| json!({"__typename": "StatusContext", "context": check.name, "state": upper(check.state)}))
            .collect();
        json!({"state": upper(overall), "contexts": {"totalCount": nodes.len(), "nodes": nodes}})
    };
    // Each reviewer's latest say.
    let mut latest: HashMap<&str, ReviewState> = HashMap::new();
    for review in &status.reviews {
        if review.state != ReviewState::Commented {
            latest.insert(&review.author, review.state);
        }
    }
    let decision = if latest.values().any(|s| *s == ReviewState::ChangesRequested) {
        "CHANGES_REQUESTED"
    } else if latest.values().any(|s| *s == ReviewState::Approved) {
        "APPROVED"
    } else {
        ""
    };
    json!({
        "state": match pull.state {
            PullState::Open => "OPEN",
            PullState::Merged => "MERGED",
            PullState::Closed => "CLOSED",
        },
        "mergeable": match status.mergeable {
            Some(true) => "MERGEABLE",
            Some(false) => "CONFLICTING",
            None => "UNKNOWN",
        },
        "reviewDecision": decision,
        "isDraft": pull.draft,
        "headRefName": pull.head,
        "baseRefName": pull.base,
        "reviews": {"totalCount": status.reviews.len()},
        "comments": {"totalCount": comments},
        "commits": {"nodes": [{"commit": {"oid": pull.head_sha, "statusCheckRollup": rollup}}]},
    })
}

async fn check(state: &AppState, pull: &db::WatchedPull, claim: i64) -> anyhow::Result<()> {
    // A change a worker kept and didn't save past is told first, to the session it was for, before GitHub is read: it
    // needs nothing of GitHub, so a repository gone or out of reach doesn't hold it back (ADR 38).
    let key = watch_key(pull);
    let kept = match outbox::pending(&state.db, kinds::PULL_WATCH, &key).await? {
        Some((session, pending)) => match serde_json::from_value::<KeptChange>(pending) {
            Ok(change) => Some((session, change)),
            Err(e) => {
                tracing::warn!(repo = %pull.repo, number = pull.number, error = %e, "a kept change that can't be read");
                None
            }
        },
        None => None,
    };
    if let Some((session, change)) = &kept {
        tell_change(state, *session, claim, change).await?;
    }
    // Watched as whoever the session acts as on the repository (ADR 29), which can read it.
    let session = db::get_session(&state.db, pull.session_id).await?;
    let credential = session.and_then(|session| {
        session
            .context()
            .repo_credential(&pull.repo)
            .map(str::to_owned)
    });
    sloppod_github::record_credential(credential.as_deref());
    let (forge, found) = read(state, pull, credential.as_deref()).await?;
    let found = &found;
    let before: Option<Seen> = pull
        .observed
        .clone()
        .and_then(|seen| serde_json::from_value(seen).ok());
    let mut now = observe(before.as_ref(), found);
    // Its post on the board, and the files its branch changes against its base when that's new (ADR 33).
    if let (Some(branch), Some(base)) =
        (found["headRefName"].as_str(), found["baseRefName"].as_str())
    {
        let seen = db::PullSeen {
            owner: &pull.owner,
            repo: &pull.repo,
            session: pull.session_id,
            number: pull.number,
            branch,
            base,
            state: &now.state,
        };
        if let Err(e) = crate::board::pull_seen(&state.db, &state.hub, &*forge, &seen).await {
            tracing::warn!(repo = %pull.repo, number = pull.number, error = ?e, "posting a pull request on the board");
        }
        // A merge isn't saved, which would end the watch, until the sessions sharing its files are told; the next poll
        // tries again.
        if now.state == "MERGED"
            && before
                .as_ref()
                .is_none_or(|before| before.state != "MERGED")
        {
            let receipt = Receipt::claimed(
                kinds::PULL_WATCH,
                claim,
                fingerprint(&[&watch_key(pull), "merged"]),
            );
            crate::board::merged(&state.db, &state.hub, &*forge, &seen, &receipt)
                .await
                .context("telling the sessions sharing a merged pull request's files")?;
        }
    }
    let told = told_from(kept.as_ref(), pull.session_id, before.as_ref());
    let mut changes = changes(&pull.repo, pull.number as u64, told, &now);
    // Items linked to it move with it (ADR 30).
    let target = pull_ref(&pull.repo, pull.number as u64);
    let status = sloppod_work::follow::pull_status(&now.state);
    if let Err(e) = sloppod_work::follow::follow(
        &state.db,
        &pull.owner,
        sloppod_work::rules::LinkKind::PullRequest,
        &target,
        status,
    )
    .await
    {
        tracing::warn!(repo = %pull.repo, number = pull.number, error = ?e, "moving the items linked to a pull request");
    }
    if now.state == "MERGED" && told.is_none_or(|told| told.state != "MERGED") {
        match sloppod_work::follow::left_to_issues(&state.db, &pull.owner, &target, pull.session_id)
            .await
        {
            Ok(waiting) => changes.extend(waiting.iter().map(last_part)),
            Err(e) => {
                tracing::warn!(repo = %pull.repo, number = pull.number, error = ?e, "finding items left to their issues")
            }
        }
    }
    // Kept, then told, before what was seen is saved, so neither a restart nor a failure to queue in between loses it,
    // and told once (ADR 38): it's queued only while the claim is current, under a receipt for this change from what
    // was told before, so a worker that tells it again after its claim lapsed, or after one that died before saving,
    // has its copy dropped. Saving forgets it.
    let changed_now = !changes.is_empty();
    if changed_now {
        let texts: Vec<&str> = changes.iter().map(|c| c.text.as_str()).collect();
        let change = KeptChange {
            text: format!("sloppod: {}", texts.join(" ")),
            act: changes.iter().any(|c| c.act),
            notice: format!("{:016x}", change_notice(pull, told, &now)?),
            observed: now.clone(),
        };
        if !outbox::put(
            &state.db,
            kinds::PULL_WATCH,
            &key,
            claim,
            pull.session_id,
            &serde_json::to_value(&change)?,
        )
        .await?
        {
            anyhow::bail!("its claim lapsed before what changed was kept");
        }
        tell_change(state, pull.session_id, claim, &change).await?;
    }
    // Stuck (#706): its session is told, once per head and state, unless it's archived or being archived, by the test
    // news's wake makes, read after GitHub answered; then its owner is, as what was seen is saved. A state is marked
    // told to the session only once the notice is queued, so a session resumed after that read is told at the next
    // check. The notice has its own receipt, for the head and the state, so a worker that tells it again after one that
    // died before saving has its copy dropped, whatever else changed in between.
    let (at, after) = (Utc::now(), state.config.pull_stuck_after.get());
    if !db::archived_for_news(&state.db, pull.session_id).await? {
        let mut told = now.clone();
        if let Some(text) = newly_stuck(
            &pull.repo,
            pull.number as u64,
            &mut told,
            at,
            after,
            pull.session_id,
        ) {
            let text =
                format!("sloppod: {text} If it's meant to wait, tell the user what it waits on.");
            let receipt = stuck_receipt(pull, claim, &told);
            if !state.hub.notify_once(pull.session_id, text, &receipt).await {
                anyhow::bail!(
                    "its session's queue didn't keep that it's stuck; told at the next check"
                );
            }
            now = told;
        }
    }
    let (make, retract) = owner_plan(
        &pull.repo,
        pull.number as u64,
        &now,
        at,
        after,
        pull.session_id,
    );
    let on = if make.is_some() || retract {
        db::root_of(&state.db, pull.session_id).await?
    } else {
        pull.session_id
    };
    let owner = OwnerAlert {
        on,
        make: make.as_deref(),
        retract,
    };
    let changed = before.as_ref() != Some(&now) || kept.is_some() || changed_now;
    for row in save(&state.db, pull, claim, &now, changed, &owner).await? {
        state.hub.broadcast_highlight(&row.to_api());
    }
    // Recorded once saved, so a restart doesn't record them twice.
    if let Some(result) = settled(before.as_ref(), &now) {
        state.events.emit(
            pull.session_id,
            sloppod_observe::events::checks(&pull.repo, pull.number, result),
        );
    }
    if now.state != "OPEN"
        && before
            .as_ref()
            .is_none_or(|before| before.state != now.state)
    {
        state.events.emit(
            pull.session_id,
            sloppod_observe::events::pull_request_ended(
                &pull.repo,
                pull.number,
                now.state == "MERGED",
                chrono::Utc::now() - pull.proposed_at,
            ),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn seen(checks: &str, mergeable: &str, feedback: u64) -> Seen {
        Seen {
            state: "OPEN".into(),
            mergeable: mergeable.into(),
            checks: checks.into(),
            checked: String::new(),
            failing: Vec::new(),
            feedback,
            ..Default::default()
        }
    }

    #[test]
    fn reads_what_github_says() {
        let pull = json!({
            "state": "OPEN", "mergeable": "UNKNOWN",
            "reviews": {"totalCount": 1}, "comments": {"totalCount": 2},
            "reviewThreads": {"totalCount": 1, "nodes": [{"comments": {"totalCount": 2}}]},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE", "contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "check", "conclusion": "FAILURE"},
                {"__typename": "CheckRun", "name": "ui", "conclusion": "SUCCESS"},
                {"__typename": "StatusContext", "context": "ci/legacy", "state": "ERROR"},
            ]}}}}]},
        });
        let before = seen("SUCCESS", "MERGEABLE", 0);
        let now = observe(Some(&before), &pull);
        assert_eq!(now.checks, "FAILURE");
        assert_eq!(now.failing, ["check", "ci/legacy"]);
        assert_eq!(now.mergeable, "MERGEABLE", "UNKNOWN keeps what was known");
        assert_eq!(now.feedback, 5);
        // A reply in an existing thread counts, though no review, comment or thread is new.
        let mut replied = pull.clone();
        replied["reviewThreads"]["nodes"][0]["comments"]["totalCount"] = json!(3);
        assert_eq!(observe(Some(&now), &replied).feedback, 6);

        // Checks still running keep their last settled state.
        let mut running = pull.clone();
        running["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"] = json!("PENDING");
        assert_eq!(observe(Some(&now), &running).checks, "FAILURE");
    }

    #[test]
    fn reads_what_a_forgejo_says_as_what_github_does() {
        use sloppod_contracts::forge::{Check, Pull, Review};
        let review = |author: &str, state| Review {
            id: author.into(),
            author: author.into(),
            state,
            body: String::new(),
            url: String::new(),
        };
        let check = |name: &str, state| Check {
            name: name.into(),
            state,
            url: None,
        };
        let mut status = PullStatus {
            pull: Pull {
                number: 7,
                url: "https://git.example.com/o/r/pulls/7".into(),
                title: "T".into(),
                body: String::new(),
                state: PullState::Open,
                draft: false,
                author: "octo".into(),
                base: "main".into(),
                head: "sloppod/s".into(),
                head_repo: Some("git.example.com/o/r".into()),
                head_sha: "abc".into(),
            },
            checks: vec![
                check("ci/test", CheckState::Failure),
                check("ci/lint", CheckState::Success),
            ],
            reviews: vec![
                review("ada", ReviewState::ChangesRequested),
                review("bo", ReviewState::Commented),
            ],
            mergeable: Some(false),
        };
        let now = observe(None, &as_github_answers(&status, 2));
        assert_eq!(now.state, "OPEN");
        assert_eq!(now.mergeable, "CONFLICTING");
        assert_eq!(
            (now.checks.as_str(), now.checked.as_str()),
            ("FAILURE", "abc")
        );
        assert_eq!(now.failing, ["ci/test"]);
        assert_eq!(now.feedback, 4);
        assert_eq!(now.review, "CHANGES_REQUESTED");
        assert!(now.has_checks && !now.partial);

        // Pending checks keep what settled; merged, it ends.
        status.checks[0].state = CheckState::Pending;
        status.pull.state = PullState::Merged;
        status.mergeable = None;
        let later = observe(Some(&now), &as_github_answers(&status, 2));
        assert_eq!(later.state, "MERGED");
        assert_eq!(later.checks, "FAILURE");
        assert_eq!(
            later.mergeable, "CONFLICTING",
            "unknown keeps what was known"
        );
        // Without checks there's nothing settled to say.
        status.checks.clear();
        assert_eq!(observe(None, &as_github_answers(&status, 0)).checks, "");
    }

    #[test]
    fn checks_settle_as_passed_failed_or_flaky() {
        let on = |checks: &str, commit: &str| Seen {
            checked: commit.into(),
            ..seen(checks, "MERGEABLE", 0)
        };
        // Not settled yet, at first sight or since.
        assert_eq!(settled(None, &on("", "")), None);
        assert_eq!(settled(None, &on("SUCCESS", "a")), Some("passed"));
        assert_eq!(
            settled(Some(&on("SUCCESS", "a")), &on("SUCCESS", "a")),
            None
        );
        // A new commit's checks settle, whether or not they end as the last ones did.
        assert_eq!(
            settled(Some(&on("SUCCESS", "a")), &on("SUCCESS", "b")),
            Some("passed")
        );
        assert_eq!(
            settled(Some(&on("SUCCESS", "a")), &on("FAILURE", "b")),
            Some("failed")
        );
        assert_eq!(
            settled(Some(&on("FAILURE", "b")), &on("ERROR", "c")),
            Some("failed")
        );
        // Passing on the commit they failed on is flaky; on a new one, a fix.
        assert_eq!(
            settled(Some(&on("FAILURE", "b")), &on("SUCCESS", "b")),
            Some("flaky")
        );
        assert_eq!(
            settled(Some(&on("FAILURE", "b")), &on("SUCCESS", "c")),
            Some("passed")
        );
        // What was seen before the commit was kept is the same checks, unless they changed.
        assert_eq!(settled(Some(&on("SUCCESS", "")), &on("SUCCESS", "a")), None);
        assert_eq!(
            settled(Some(&on("FAILURE", "")), &on("SUCCESS", "a")),
            Some("passed")
        );
    }

    #[test]
    fn tells_what_changed_and_nothing_else() {
        let ok = seen("SUCCESS", "MERGEABLE", 0);
        assert!(
            changes("o/r", 7, None, &ok).is_empty(),
            "first sight of a good one"
        );
        assert!(
            changes("o/r", 7, None, &seen("SUCCESS", "MERGEABLE", 3)).is_empty(),
            "nor its reviews so far"
        );
        assert!(changes("o/r", 7, Some(&ok), &ok).is_empty());

        let mut red = ok.clone();
        red.checks = "FAILURE".into();
        red.failing = vec!["check".into()];
        let told = changes("o/r", 7, Some(&ok), &red);
        assert_eq!(told.len(), 1);
        assert!(told[0].text.starts_with("o/r#7's checks failed (check)"));
        assert!(told[0].act);
        assert!(changes("o/r", 7, Some(&red), &red).is_empty(), "said once");
        let pushed = |seen: &Seen, commit: &str| Seen {
            checked: commit.into(),
            ..seen.clone()
        };
        assert!(
            changes("o/r", 7, Some(&pushed(&red, "a")), &pushed(&red, "b"))[0]
                .text
                .starts_with("o/r#7's checks failed"),
            "and again when a new commit fails them"
        );
        assert_eq!(
            changes("o/r", 7, Some(&red), &ok),
            [Change::info("o/r#7's checks pass again.".into())]
        );

        let conflicting = seen("SUCCESS", "CONFLICTING", 0);
        assert!(
            changes("o/r", 7, Some(&ok), &conflicting)[0]
                .text
                .contains("conflicts with its base")
        );
        let reviewed = seen("SUCCESS", "MERGEABLE", 2);
        assert!(
            changes("o/r", 7, Some(&ok), &reviewed)[0]
                .text
                .contains("new reviews or comments")
        );

        let mut merged = ok.clone();
        merged.state = "MERGED".into();
        assert_eq!(
            changes("o/r", 7, Some(&ok), &merged),
            [Change::info("o/r#7 was merged.".into())]
        );
        let mut closed = red.clone();
        closed.state = "CLOSED".into();
        assert_eq!(
            changes("o/r", 7, Some(&ok), &closed),
            [Change::act("o/r#7 was closed without being merged.".into())],
            "only the closing, not the checks of a closed pull request"
        );
    }

    /// The notices a watched pull request's polls give, from GitHub's answers in turn, as `check` keeps them.
    fn told(answers: &[Value]) -> Vec<String> {
        let mut before: Option<Seen> = None;
        let mut told = Vec::new();
        for answer in answers {
            let now = observe(before.as_ref(), answer);
            told.extend(
                changes("o/r", 7, before.as_ref(), &now)
                    .into_iter()
                    .map(|c| c.text),
            );
            before = Some(now);
        }
        told
    }

    fn mergeable(m: &str) -> Value {
        json!({"state": "OPEN", "mergeable": m})
    }

    #[test]
    fn a_conflict_is_told_once_however_it_was_seen_before() {
        let conflicts = |told: &[String]| {
            told.iter()
                .filter(|t| t.contains("conflicts with its base"))
                .count()
        };
        for answers in [
            // Mergeable, then a base change: GitHub works it out again, then conflicts.
            vec![
                "MERGEABLE",
                "UNKNOWN",
                "CONFLICTING",
                "UNKNOWN",
                "CONFLICTING",
            ],
            // Never known to be mergeable: first seen while GitHub still works it out.
            vec!["UNKNOWN", "UNKNOWN", "CONFLICTING", "CONFLICTING"],
            // Conflicting from the first look (#377).
            vec!["CONFLICTING", "UNKNOWN", "CONFLICTING"],
        ] {
            let answers: Vec<Value> = answers.into_iter().map(mergeable).collect();
            let told = told(&answers);
            assert_eq!(conflicts(&told), 1, "{answers:?}: {told:?}");
            assert_eq!(told.len(), 1, "{told:?}");
        }
        // Resolved and conflicting again is told again.
        let again = told(&["CONFLICTING", "MERGEABLE", "CONFLICTING"].map(mergeable));
        assert_eq!(conflicts(&again), 2);
    }

    fn at(time: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(time)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// #706 as GitHub answered for it: blocked, and no checks at all.
    fn blocked_without_checks() -> Value {
        json!({
            "state": "OPEN", "mergeable": "MERGEABLE", "mergeStateStatus": "BLOCKED", "isDraft": false,
            "updatedAt": "2026-12-07T19:19:30Z",
            "commits": {"nodes": [{"commit": {"oid": "cee75f7",
                "statusCheckRollup": null}}]},
        })
    }

    #[test]
    fn reads_merge_state_and_activity() {
        let now = observe(None, &blocked_without_checks());
        assert_eq!(now.merge_state, "BLOCKED");
        assert_eq!(now.head, "cee75f7");
        assert!(!now.has_checks);
        assert_eq!(now.active_at, Some(at("2026-12-07T19:19:30Z")));

        // A check run starting is activity, and a check.
        let mut running = blocked_without_checks();
        running["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = json!({"state": "PENDING", "contexts": {
            "totalCount": 1,
            "nodes": [{"__typename": "CheckRun", "name": "check", "startedAt": "2026-12-07T19:25:00Z", "completedAt": null}],
        }});
        let later = observe(Some(&now), &running);
        assert!(later.has_checks);
        assert_eq!(later.active_at, Some(at("2026-12-07T19:25:00Z")));

        // GitHub working the state out doesn't replace a known one; never known, it's UNKNOWN.
        let mut unknown = blocked_without_checks();
        unknown["mergeStateStatus"] = json!("UNKNOWN");
        assert_eq!(observe(Some(&now), &unknown).merge_state, "BLOCKED");
        assert_eq!(observe(None, &unknown).merge_state, "UNKNOWN");
    }

    #[test]
    fn a_stuck_pull_request_is_told_once_per_head_and_state() {
        let hour = Some(chrono::Duration::hours(1));
        let mut now = observe(None, &blocked_without_checks());
        // Not yet: under an hour since anything happened.
        assert_eq!(
            newly_stuck(
                "o/r",
                706,
                &mut now,
                at("2026-12-07T20:19:00Z"),
                hour,
                Uuid::nil()
            ),
            None
        );
        let text = newly_stuck(
            "o/r",
            706,
            &mut now,
            at("2026-12-07T20:20:00Z"),
            hour,
            Uuid::nil(),
        )
        .unwrap();
        assert!(text.starts_with(
            "o/r#706 looks stuck: it's open and BLOCKED, and nothing has happened on it for 1h"
        ));
        assert!(text.contains("git commit --allow-empty"), "{text}");
        assert_eq!(
            newly_stuck(
                "o/r",
                706,
                &mut now,
                at("2026-12-08T09:00:00Z"),
                hour,
                Uuid::nil()
            ),
            None,
            "told once, not each poll"
        );
        // Off, never.
        let mut fresh = observe(None, &blocked_without_checks());
        assert_eq!(
            newly_stuck(
                "o/r",
                706,
                &mut fresh,
                at("2026-12-09T00:00:00Z"),
                None,
                Uuid::nil()
            ),
            None
        );

        // Behind its base on the same head is a new state: told again, with what unsticks that.
        let mut behind = blocked_without_checks();
        behind["mergeStateStatus"] = json!("BEHIND");
        let mut now = observe(Some(&now), &behind);
        let text = newly_stuck(
            "o/r",
            706,
            &mut now,
            at("2026-12-08T09:00:00Z"),
            hour,
            Uuid::nil(),
        )
        .unwrap();
        assert!(text.contains("merge the base into it"), "{text}");
        // Back to a state it was told of at this head: not again, however often it alternates.
        let mut now = observe(Some(&now), &blocked_without_checks());
        assert_eq!(
            newly_stuck(
                "o/r",
                706,
                &mut now,
                at("2026-12-08T09:05:00Z"),
                hour,
                Uuid::nil()
            ),
            None
        );
        let mut now = observe(Some(&now), &behind);
        assert_eq!(
            newly_stuck(
                "o/r",
                706,
                &mut now,
                at("2026-12-08T09:10:00Z"),
                hour,
                Uuid::nil()
            ),
            None
        );

        // A new head that's stuck too is told again; one that's quiet only since its push, not yet.
        let mut pushed = behind.clone();
        pushed["commits"]["nodes"][0]["commit"]["oid"] = json!("abc1234");
        pushed["updatedAt"] = json!("2026-12-08T09:00:00Z");
        let mut now = observe(Some(&now), &pushed);
        assert!(now.stuck.is_empty(), "told afresh for a new head");
        assert_eq!(
            newly_stuck(
                "o/r",
                706,
                &mut now,
                at("2026-12-08T09:30:00Z"),
                hour,
                Uuid::nil()
            ),
            None
        );
        assert!(
            newly_stuck(
                "o/r",
                706,
                &mut now,
                at("2026-12-08T10:30:00Z"),
                hour,
                Uuid::nil()
            )
            .is_some()
        );
        // Another session's watch took it over on the same stuck head: that session is told too.
        let mut taken_over = now.clone();
        assert!(
            newly_stuck(
                "o/r",
                706,
                &mut taken_over,
                at("2026-12-08T10:31:00Z"),
                hour,
                Uuid::now_v7()
            )
            .is_some()
        );
    }

    #[test]
    fn a_new_head_doesnt_keep_the_old_heads_state() {
        let mut dirty = blocked_without_checks();
        dirty["mergeStateStatus"] = json!("DIRTY");
        let before = observe(None, &dirty);
        // The push that resolved the conflict, while GitHub works the new head's state out.
        let mut pushed = blocked_without_checks();
        pushed["mergeStateStatus"] = json!("UNKNOWN");
        pushed["commits"]["nodes"][0]["commit"]["oid"] = json!("abc1234");
        let now = observe(Some(&before), &pushed);
        assert_eq!(now.merge_state, "UNKNOWN");
        let text = stuck_text("o/r", 7, &now, chrono::Duration::hours(1));
        assert!(!text.contains("conflicts"), "{text}");
    }

    #[test]
    fn a_running_check_is_activity_while_it_runs() {
        let running_at = at("2026-12-07T21:00:00Z");
        let abandoned_at = at("2026-12-08T02:00:00Z");
        let quarter = chrono::Duration::minutes(15);
        let with = |check: Value| {
            let mut pull = blocked_without_checks();
            pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"] =
                json!({"state": "PENDING", "contexts": {"totalCount": 1, "nodes": [check]}});
            observe(None, &pull)
        };
        let running = with(
            json!({"__typename": "CheckRun", "name": "images", "status": "IN_PROGRESS",
            "startedAt": "2026-12-07T19:25:00Z", "completedAt": null}),
        );
        assert!(running.running);
        assert!(!is_stuck(&running, running_at, quarter));
        assert!(
            !is_stuck(&running, at("2026-12-12T00:00:00Z"), quarter),
            "a run GitHub says is in progress is, however long: self-hosted runners and other apps' checks may run \
             for days"
        );
        let pending = with(
            json!({"__typename": "StatusContext", "context": "ci", "state": "PENDING", "createdAt": "2026-12-07T19:25:00Z"}),
        );
        assert!(!is_stuck(&pending, running_at, quarter));
        assert!(
            is_stuck(&pending, abandoned_at, quarter),
            "a pending status nobody finished ages out"
        );
        // Queued and never started, it isn't running.
        let queued = with(
            json!({"__typename": "CheckRun", "name": "images", "status": "QUEUED",
            "startedAt": "2026-12-07T19:25:00Z", "completedAt": null}),
        );
        assert!(is_stuck(&queued, running_at, quarter));
    }

    #[test]
    fn checks_it_didnt_read_may_be_recent() {
        let mut many = blocked_without_checks();
        many["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = json!({"state": "PENDING", "contexts": {
            "totalCount": 150,
            "nodes": [{"__typename": "CheckRun", "name": "check", "startedAt": "2026-12-07T19:25:00Z", "completedAt": null}],
        }});
        let now = observe(None, &many);
        assert!(now.partial);
        assert!(!is_stuck(
            &now,
            at("2026-12-09T00:00:00Z"),
            chrono::Duration::hours(1)
        ));
    }

    #[test]
    fn a_missing_review_isnt_told_to_push() {
        let mut review = blocked_without_checks();
        review["reviewDecision"] = json!("REVIEW_REQUIRED");
        let text = stuck_text(
            "o/r",
            7,
            &observe(None, &review),
            chrono::Duration::hours(1),
        );
        assert!(text.contains("needs an approving review"), "{text}");
        assert!(!text.contains("--allow-empty"), "{text}");
        // Without a review required and without checks, a push is offered only if a workflow should run for it, path filters included.
        let text = stuck_text(
            "o/r",
            7,
            &observe(None, &blocked_without_checks()),
            chrono::Duration::hours(1),
        );
        assert!(
            text.contains("path filters its changes") && text.contains("--allow-empty"),
            "{text}"
        );
    }

    #[test]
    fn only_a_pull_request_that_cant_merge_is_stuck() {
        let hour = chrono::Duration::hours(1);
        let long_after = at("2026-12-09T00:00:00Z");
        let with = |field: &str, value: Value| {
            let mut pull = blocked_without_checks();
            pull[field] = value;
            observe(None, &pull)
        };
        assert!(is_stuck(&with("state", json!("OPEN")), long_after, hour));
        for state in ["DIRTY", "UNSTABLE", "UNKNOWN", "BEHIND"] {
            assert!(
                is_stuck(&with("mergeStateStatus", json!(state)), long_after, hour),
                "{state}"
            );
        }
        // Waiting on a person to merge it, or merging by itself.
        assert!(!is_stuck(
            &with("mergeStateStatus", json!("CLEAN")),
            long_after,
            hour
        ));
        assert!(!is_stuck(
            &with("mergeStateStatus", json!("HAS_HOOKS")),
            long_after,
            hour
        ));
        assert!(!is_stuck(&with("isDraft", json!(true)), long_after, hour));
        assert!(!is_stuck(&with("state", json!("MERGED")), long_after, hour));

        let failed = stuck_text("o/r", 7, &with("mergeStateStatus", json!("UNSTABLE")), hour);
        assert!(failed.contains("--log-failed"), "{failed}");
        let dirty = stuck_text("o/r", 7, &with("mergeStateStatus", json!("DIRTY")), hour);
        assert!(dirty.contains("merge the base into it"), "{dirty}");
        let mut checked = with("mergeStateStatus", json!("BLOCKED"));
        checked.has_checks = true;
        let pending = stuck_text("o/r", 7, &checked, hour);
        assert!(pending.contains("gh pr checks 7 --repo o/r"), "{pending}");
        assert_eq!(humanize(chrono::Duration::minutes(90)), "90m");
        assert_eq!(humanize(chrono::Duration::days(2)), "2d");
    }

    #[test]
    fn failed_polls_warn_when_they_repeat() {
        let mut failures = Failures::default();
        let warned: Vec<bool> = (0..40).map(|_| failures.failed("o/r", 7)).collect();
        let at: Vec<usize> = warned
            .iter()
            .enumerate()
            .filter(|(_, w)| **w)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(
            at,
            [WARN_AFTER as usize, (WARN_AFTER + WARN_EVERY) as usize]
        );
        assert!(!failures.failed("o/r", 8), "counted per pull request");
        assert_eq!(failures.worked("o/r", 7), Some(40));
        assert_eq!(
            failures.worked("o/r", 8),
            None,
            "one failure wasn't warned about"
        );
        assert!(!failures.failed("o/r", 7), "counted afresh");
    }

    /// A pull request opened by an executed proposal of a new session's, for the watch.
    async fn opened(db: &sqlx::PgPool, number: u64) -> uuid::Uuid {
        executed(db, "github.pr.create", number).await
    }

    /// A new session's executed proposal of `kind` that came to pull request `number`.
    async fn executed(db: &sqlx::PgPool, kind: &str, number: u64) -> uuid::Uuid {
        use sloppod_protocol::api::ProposalStatus;
        let s = sloppod_db::test_util::session(db, "dev").await;
        let payload = json!({"repo": "o/r"});
        let id = db::insert_proposal(db, s, kind, ProposalStatus::Pending, &payload)
            .await
            .unwrap()
            .id;
        db::decide_proposal(db, id, ProposalStatus::Approved, &payload, None, "dev")
            .await
            .unwrap()
            .unwrap();
        let result = json!({"number": number});
        db::finish_proposal(db, id, ProposalStatus::Executed, Some(&result), None)
            .await
            .unwrap();
        s
    }

    /// Two replicas watching at once check a pull request once, and one whose claim lapsed while it read doesn't save
    /// what it saw over what the replica that claimed it since saw (ADR 38).
    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn two_replicas_watching_check_a_pull_request_once(db: sqlx::PgPool) {
        // Two proposals that came to the same pull request, and another beside it in the same pass.
        opened(&db, 7).await;
        opened(&db, 7).await;
        opened(&db, 8).await;
        let list = |only: Option<String>| {
            let db = db.clone();
            async move { current(&db, &db::watched_pulls(&db).await?, only).await }
        };
        let acted =
            sloppod_db::claims::test_util::two_runners(&db, kinds::PULL_WATCH, list, watch_key)
                .await;
        assert_eq!(
            acted,
            [("o/r#7".to_owned(), 1), ("o/r#8".to_owned(), 1)].into()
        );

        let pull = db::watched_pulls(&db).await.unwrap().remove(0);
        let (old, new) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        for replica in [old, new] {
            sloppod_db::replicas::register(&db, replica, None)
                .await
                .unwrap();
        }
        let key = [watch_key(&pull)];
        let stale = claims::take(&db, kinds::PULL_WATCH, &key, old)
            .await
            .unwrap()[&key[0]];
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '1 minute' where id = $1",
        )
        .bind(old)
        .execute(&db)
        .await
        .unwrap();
        let current = claims::take(&db, kinds::PULL_WATCH, &key, new)
            .await
            .unwrap()[&key[0]];
        let merged = Seen {
            state: "MERGED".into(),
            ..seen("SUCCESS", "MERGEABLE", 0)
        };
        save(&db, &pull, current, &merged, true, &OwnerAlert::default())
            .await
            .unwrap();
        assert!(
            save(
                &db,
                &pull,
                stale,
                &seen("FAILURE", "MERGEABLE", 0),
                true,
                &OwnerAlert::default()
            )
            .await
            .is_err()
        );
        let observed: serde_json::Value = sqlx::query_scalar(
            "select observed from pull_watches where repo = 'o/r' and number = 7",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(observed["state"], "MERGED");

        // What it tells is queued once: not under the stale claim, and not twice under the current one, as when a
        // worker died after telling it and before saving what it saw.
        use sloppod_db::notices::{Saved, save_queue_once};
        let before = seen("SUCCESS", "MERGEABLE", 0);
        let receipt = |claim| change_receipt(&pull, claim, Some(&before), &merged).unwrap();
        let queue = [json!({"text": "merged"})];
        let save = |claim| {
            let receipt = receipt(claim);
            let (db, queue, session) = (&db, &queue, pull.session_id);
            async move {
                save_queue_once(db, session, queue, &receipt, None)
                    .await
                    .map(|s| s.written().unwrap())
            }
        };
        assert_eq!(save(stale).await.unwrap(), Saved::Stale);
        assert_eq!(save(current).await.unwrap(), Saved::Kept);
        assert_eq!(save(current).await.unwrap(), Saved::Duplicate);

        // The same change coming round again, from an observation saved since, is told again.
        let mut later = pull.clone();
        later.observed_at = Some(chrono::Utc::now());
        let again = change_receipt(&later, current, Some(&before), &merged).unwrap();
        assert_ne!(again.notice_id(), receipt(current).notice_id());
        assert_eq!(
            save_queue_once(&db, pull.session_id, &queue, &again, None)
                .await
                .unwrap()
                .written()
                .unwrap(),
            Saved::Kept
        );
    }

    /// A worker that kept a change and died before saving what it saw leaves it for whoever takes the watch over, which
    /// tells it and tells what's new from what that worker saw, not from what was saved: the change it kept isn't told
    /// a second time alongside the new one (ADR 38). Saving forgets it.
    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_kept_change_is_told_by_the_next_worker_and_not_again(db: sqlx::PgPool) {
        opened(&db, 7).await;
        let pull = db::watched_pulls(&db).await.unwrap().remove(0);
        let (old, new) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        for replica in [old, new] {
            sloppod_db::replicas::register(&db, replica, None)
                .await
                .unwrap();
        }
        let key = [watch_key(&pull)];
        let stale = claims::take(&db, kinds::PULL_WATCH, &key, old)
            .await
            .unwrap()[&key[0]];
        let before = seen("SUCCESS", "MERGEABLE", 0);
        let failed = seen("FAILURE", "MERGEABLE", 0);
        let told = changes("o/r", 7, Some(&before), &failed);
        assert_eq!(told.len(), 1);
        let change = KeptChange {
            text: told[0].text.clone(),
            act: told[0].act,
            notice: format!(
                "{:016x}",
                change_notice(&pull, Some(&before), &failed).unwrap()
            ),
            observed: failed.clone(),
        };
        let value = serde_json::to_value(&change).unwrap();
        assert!(
            outbox::put(
                &db,
                kinds::PULL_WATCH,
                &key[0],
                stale,
                pull.session_id,
                &value
            )
            .await
            .unwrap()
        );

        // The old worker dies before saving, and the pull request is reviewed before the new one looks.
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '1 minute' where id = $1",
        )
        .bind(old)
        .execute(&db)
        .await
        .unwrap();
        let current = claims::take(&db, kinds::PULL_WATCH, &key, new)
            .await
            .unwrap()[&key[0]];
        let (kept_for, pending) = outbox::pending(&db, kinds::PULL_WATCH, &key[0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept_for, pull.session_id);
        let kept = (
            kept_for,
            serde_json::from_value::<KeptChange>(pending).unwrap(),
        );
        assert_eq!(kept.1, change);
        let reviewed = seen("FAILURE", "MERGEABLE", 1);
        let from_saved = changes("o/r", 7, Some(&before), &reviewed);
        assert_eq!(from_saved.len(), 2, "the failure again, and the review");
        let told = told_from(Some(&kept), pull.session_id, Some(&before));
        let from_kept = changes("o/r", 7, told, &reviewed);
        assert_eq!(from_kept.len(), 1);
        assert_ne!(from_kept[0].text, change.text);
        // A session the watch is for now that wasn't told the kept change is told from what was saved.
        let other = uuid::Uuid::now_v7();
        assert_eq!(told_from(Some(&kept), other, Some(&before)), Some(&before));

        save(&db, &pull, current, &reviewed, true, &OwnerAlert::default())
            .await
            .unwrap();
        assert_eq!(
            outbox::pending(&db, kinds::PULL_WATCH, &key[0])
                .await
                .unwrap(),
            None
        );
    }

    /// A receipt's input is what it was before `Seen` grew its other fields, so a notice queued by a replica on the
    /// older build and retried on this one keeps its receipt.
    #[test]
    fn a_receipt_reads_as_it_did_before_the_upgrade() {
        let seen = Seen {
            checked: "abc".into(),
            failing: vec!["check".into()],
            stuck: vec!["BLOCKED".into()],
            ..seen("FAILURE", "MERGEABLE", 2)
        };
        assert_eq!(
            serde_json::to_string(&Some(seen.told_from())).unwrap(),
            r#"{"state":"OPEN","mergeable":"MERGEABLE","checks":"FAILURE","checked":"abc","failing":["check"],"feedback":2}"#
        );
        assert_eq!(
            serde_json::to_string(&None::<&Seen>.map(Seen::told_from)).unwrap(),
            "null"
        );
    }

    /// A worker that told a change and died before saving is followed by one that tells it from the same saved
    /// observation: activity alone moving in between doesn't make it a new change.
    #[test]
    fn a_change_keeps_its_receipt_while_only_activity_moves() {
        let pull = db::WatchedPull {
            session_id: uuid::Uuid::nil(),
            owner: "dev".into(),
            repo: "o/r".into(),
            number: 7,
            proposed_at: chrono::Utc::now(),
            observed: None,
            observed_at: None,
        };
        let before = seen("SUCCESS", "MERGEABLE", 0);
        let failed = Seen {
            checks: "FAILURE".into(),
            active_at: Some(at("2026-12-07T20:00:00Z")),
            ..before.clone()
        };
        let later = Seen {
            active_at: Some(at("2026-12-07T20:05:00Z")),
            ..failed.clone()
        };
        let receipt = |now: &Seen| {
            change_receipt(&pull, 1, Some(&before), now)
                .unwrap()
                .notice_id()
        };
        assert_eq!(receipt(&failed), receipt(&later));
        let reviewed = Seen {
            feedback: 1,
            ..later.clone()
        };
        assert_ne!(
            receipt(&later),
            receipt(&reviewed),
            "another change is another notice"
        );
    }

    #[test]
    fn a_stuck_notice_keeps_its_receipt_whatever_else_changed() {
        let pull = db::WatchedPull {
            session_id: uuid::Uuid::nil(),
            owner: "dev".into(),
            repo: "o/r".into(),
            number: 706,
            proposed_at: chrono::Utc::now(),
            observed: None,
            observed_at: None,
        };
        let first = observe(None, &blocked_without_checks());
        // A comment landed and it went quiet again before a worker that died before saving was followed.
        let mut commented = blocked_without_checks();
        commented["updatedAt"] = json!("2026-12-07T21:00:00Z");
        commented["comments"] = json!({"totalCount": 1});
        let later = observe(None, &commented);
        assert_ne!(first, later);
        assert_eq!(
            stuck_receipt(&pull, 1, &first).notice_id(),
            stuck_receipt(&pull, 1, &later).notice_id()
        );
        let mut behind = commented.clone();
        behind["mergeStateStatus"] = json!("BEHIND");
        assert_ne!(
            stuck_receipt(&pull, 1, &first).notice_id(),
            stuck_receipt(&pull, 1, &observe(None, &behind)).notice_id(),
            "another state is another notice"
        );
    }

    /// The owner hears of a stuck pull request, once, on the root of the watching session's tree, when the session is
    /// being archived or archived by the time what was seen is saved; otherwise only the session is told. The highlight
    /// is taken back once the pull request isn't stuck any more.
    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn an_archived_sessions_stuck_pull_request_reaches_the_owner(db: sqlx::PgPool) {
        let session = opened(&db, 7).await;
        let pull = db::watched_pulls(&db).await.unwrap().remove(0);
        let replica = uuid::Uuid::now_v7();
        sloppod_db::replicas::register(&db, replica, None)
            .await
            .unwrap();
        let key = [watch_key(&pull)];
        let claim = claims::take(&db, kinds::PULL_WATCH, &key, replica)
            .await
            .unwrap()[&key[0]];
        let stuck = OwnerAlert {
            on: session,
            make: Some("o/r#7 looks stuck"),
            retract: false,
        };
        let seen = observe(None, &blocked_without_checks());
        assert!(
            save(&db, &pull, claim, &seen, true, &stuck)
                .await
                .unwrap()
                .is_empty(),
            "a session news wakes is told itself"
        );
        sqlx::query("update sessions set archive_started_at = now() where id = $1")
            .bind(session)
            .execute(&db)
            .await
            .unwrap();
        let made = save(&db, &pull, claim, &seen, false, &stuck).await.unwrap();
        assert_eq!(made.len(), 1, "a highlight for the owner");
        assert!(
            made[0].text.ends_with("o/r#7 looks stuck"),
            "{}",
            made[0].text
        );
        // Kept with what was seen, so the next check doesn't make it again, and can take it back.
        let observed = || async {
            let observed: Value = sqlx::query_scalar(
                "select observed from pull_watches where repo = 'o/r' and number = 7",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            serde_json::from_value::<Seen>(observed).unwrap()
        };
        let kept = observed().await;
        let shown = kept.owner_highlight.clone().unwrap();
        assert_eq!((shown.id, shown.state.as_str()), (made[0].id, "BLOCKED"));
        assert!(
            save(&db, &pull, claim, &kept, false, &OwnerAlert::default())
                .await
                .unwrap()
                .is_empty(),
            "nothing to make or take back"
        );

        // Merged: the highlight is taken back, and the watch's last save forgets it.
        let merged = Seen {
            state: "MERGED".into(),
            ..kept.clone()
        };
        let back = OwnerAlert {
            on: session,
            make: None,
            retract: true,
        };
        let taken = save(&db, &pull, claim, &merged, true, &back).await.unwrap();
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].id, made[0].id);
        assert!(taken[0].retracted_at.is_some());
        assert_eq!(observed().await.owner_highlight, None);

        // Stuck again while archived, then the owner resumes the session: it's told itself, so the owner's highlight,
        // which says it's archived, is taken back, where it was made.
        let again = save(&db, &pull, claim, &kept, true, &stuck).await.unwrap();
        assert_eq!(again.len(), 1);
        sqlx::query("update sessions set archive_started_at = null where id = $1")
            .bind(session)
            .execute(&db)
            .await
            .unwrap();
        let elsewhere = OwnerAlert {
            on: uuid::Uuid::now_v7(),
            ..OwnerAlert::default()
        };
        // Resumed after the check decided not to tell it: kept until a check does.
        let kept = observed().await;
        assert!(
            save(&db, &pull, claim, &kept, false, &elsewhere)
                .await
                .unwrap()
                .is_empty(),
            "the session isn't told yet"
        );
        assert!(observed().await.owner_highlight.is_some());
        let told = Seen {
            stuck: vec!["BLOCKED".into()],
            stuck_watcher: Some(session),
            ..observed().await
        };
        let taken = save(&db, &pull, claim, &told, true, &elsewhere)
            .await
            .unwrap();
        assert_eq!(taken.len(), 1, "taken back from the session it's on");
        assert_eq!(taken[0].id, again[0].id);
        assert_eq!(observed().await.owner_highlight, None);
    }

    /// The owner's highlight says the state it's stuck in now: one that alternates on the same head has the stale one
    /// taken back and the current one offered, and one that isn't stuck any more has it taken back.
    #[test]
    fn the_owners_highlight_follows_the_state() {
        let quarter = Some(chrono::Duration::minutes(15));
        let long_after = at("2026-12-09T00:00:00Z");
        let shown = |now: &Seen| Seen {
            owner_highlight: Some(OwnerHighlight {
                id: Uuid::nil(),
                on: Uuid::nil(),
                watcher: Uuid::nil(),
                head: now.head.clone(),
                state: now.merge_state.clone(),
            }),
            ..now.clone()
        };
        let blocked = observe(None, &blocked_without_checks());
        let (make, retract) = owner_plan("o/r", 7, &blocked, long_after, quarter, Uuid::nil());
        assert!(
            make.is_some() && !retract,
            "offered, with none to take back"
        );
        let blocked = shown(&blocked);
        assert_eq!(
            owner_plan("o/r", 7, &blocked, long_after, quarter, Uuid::nil()),
            (None, false),
            "the one shown says it"
        );
        let mut behind = blocked_without_checks();
        behind["mergeStateStatus"] = json!("BEHIND");
        let behind = observe(Some(&blocked), &behind);
        let (make, retract) = owner_plan("o/r", 7, &behind, long_after, quarter, Uuid::nil());
        assert!(retract, "BLOCKED is stale");
        assert!(make.unwrap().contains("merge the base into it"));
        // Back to BLOCKED: the BEHIND one is stale in turn, and BLOCKED is offered again.
        let back = observe(Some(&shown(&behind)), &blocked_without_checks());
        let (make, retract) = owner_plan("o/r", 7, &back, long_after, quarter, Uuid::nil());
        assert!(retract && make.is_some());
        // Not stuck: taken back, nothing offered.
        let mut clean = blocked_without_checks();
        clean["mergeStateStatus"] = json!("CLEAN");
        let clean = observe(Some(&blocked), &clean);
        assert_eq!(
            owner_plan("o/r", 7, &clean, long_after, quarter, Uuid::nil()),
            (None, true)
        );
        // Another session's watch took the pull request over: the old one is stale, and its owner offered one.
        let (make, retract) = owner_plan("o/r", 7, &blocked, long_after, quarter, Uuid::now_v7());
        assert!(retract && make.is_some());
    }

    /// A highlight the owner saw before the session was resumed is forgotten all the same, so archiving it again gives
    /// a new one; and one whose watch lost its last session is listed for taking back, since no check will.
    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn the_owners_highlight_is_forgotten_once_seen_and_when_nothing_watches(
        db: sqlx::PgPool,
    ) {
        let session = opened(&db, 7).await;
        let pull = db::watched_pulls(&db).await.unwrap().remove(0);
        let replica = uuid::Uuid::now_v7();
        sloppod_db::replicas::register(&db, replica, None)
            .await
            .unwrap();
        let key = [watch_key(&pull)];
        let claim = claims::take(&db, kinds::PULL_WATCH, &key, replica)
            .await
            .unwrap()[&key[0]];
        let archive = |archived: bool| {
            let db = db.clone();
            async move {
                sqlx::query(
                    "update sessions set archive_started_at = case when $2 then now() end where id = $1",
                )
                .bind(session)
                .bind(archived)
                .execute(&db)
                .await
                .unwrap();
            }
        };
        let observed = || async {
            let observed: Value = sqlx::query_scalar(
                "select observed from pull_watches where repo = 'o/r' and number = 7",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            serde_json::from_value::<Seen>(observed).unwrap()
        };
        let stuck = OwnerAlert {
            on: session,
            make: Some("o/r#7 looks stuck"),
            retract: false,
        };
        let seen = observe(None, &blocked_without_checks());
        archive(true).await;
        let made = save(&db, &pull, claim, &seen, true, &stuck).await.unwrap();
        db::mark_highlight_seen(&db, session, made[0].id)
            .await
            .unwrap();
        archive(false).await;
        let none = OwnerAlert {
            on: session,
            ..OwnerAlert::default()
        };
        // Resumed and told itself.
        let told = Seen {
            stuck: vec!["BLOCKED".into()],
            stuck_watcher: Some(session),
            ..observed().await
        };
        let taken = save(&db, &pull, claim, &told, true, &none).await.unwrap();
        assert!(taken.is_empty(), "seen, so nothing to take back");
        assert_eq!(observed().await.owner_highlight, None, "but forgotten");
        archive(true).await;
        let kept = observed().await;
        let (make, _) = owner_plan(
            "o/r",
            7,
            &kept,
            at("2026-12-09T00:00:00Z"),
            Some(chrono::Duration::minutes(15)),
            session,
        );
        assert!(make.is_some(), "archived again, the owner is told again");
        let again = save(&db, &pull, claim, &kept, false, &stuck).await.unwrap();
        assert_eq!(again.len(), 1);

        assert!(
            db::unwatched_owner_highlights(&db)
                .await
                .unwrap()
                .is_empty()
        );
        // Watched only because another session set it to merge, it's still watched once the opener goes.
        let merger = executed(&db, "github.pr.merge", 7).await;
        sqlx::query("update sessions set deleted_at = now() where id = $1")
            .bind(session)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            db::unwatched_owner_highlights(&db)
                .await
                .unwrap()
                .is_empty()
        );
        let session = merger;
        sqlx::query("update sessions set deleted_at = now() where id = $1")
            .bind(session)
            .execute(&db)
            .await
            .unwrap();
        let unwatched = db::unwatched_owner_highlights(&db).await.unwrap();
        assert_eq!(unwatched.len(), 1);
        let shown: OwnerHighlight = serde_json::from_value(unwatched[0].2.clone()).unwrap();
        assert_eq!(shown.id, again[0].id);
        assert!(
            !db::forget_unwatched_owner_highlight(&db, "o/r", 7, uuid::Uuid::now_v7())
                .await
                .unwrap(),
            "not another highlight than the one read"
        );
        assert!(
            db::forget_unwatched_owner_highlight(&db, "o/r", 7, shown.id)
                .await
                .unwrap()
        );
        assert!(
            db::unwatched_owner_highlights(&db)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
