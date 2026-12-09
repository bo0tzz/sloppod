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
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::Instrument;

use sloppod_db::claims::{self, kinds};
use sloppod_db::db;
use sloppod_db::notices::{Receipt, fingerprint};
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
}

const STATUS: &str = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { \
    pullRequest(number: $number) { state mergeable headRefName baseRefName reviews { totalCount } comments { totalCount } \
    reviewThreads(first: 100) { totalCount nodes { comments { totalCount } } } commits(last: 1) { nodes { commit { oid statusCheckRollup { state \
    contexts(first: 100) { nodes { __typename ... on CheckRun { name conclusion } \
    ... on StatusContext { context state } } } } } } } } } }";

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
                 with `gh run view <run> --repo {repo} --log-failed`."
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

/// The receipt of what changed on a watched pull request, from what was seen `before` (saved at `observed_at`) to
/// what's seen `now`, under `claim`: the same for that change however many workers tell it from the same saved
/// observation, and new once another is saved, so the same change coming round again later is told again.
fn change_receipt(
    pull: &db::WatchedPull,
    claim: i64,
    before: Option<&Seen>,
    now: &Seen,
) -> anyhow::Result<Receipt> {
    let since = pull
        .observed_at
        .map(|at| at.to_rfc3339())
        .unwrap_or_default();
    let before = serde_json::to_string(&before)?;
    let now = serde_json::to_string(now)?;
    let notice = fingerprint(&[&watch_key(pull), &since, &before, &now]);
    Ok(Receipt::claimed(kinds::PULL_WATCH, claim, notice))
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

/// Saves what was seen of a watched pull request under the claim it was checked under, so a stale worker doesn't set
/// back what a newer one saw.
async fn save(
    db: &sqlx::PgPool,
    pull: &db::WatchedPull,
    claim: i64,
    seen: &Seen,
) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    if !claims::holds(&mut tx, kinds::PULL_WATCH, &watch_key(pull), claim).await? {
        anyhow::bail!("its claim lapsed before what it saw was saved");
    }
    db::save_pull_watch(
        &mut *tx,
        &pull.repo,
        pull.number,
        pull.session_id,
        &serde_json::to_value(seen)?,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn check(state: &AppState, pull: &db::WatchedPull, claim: i64) -> anyhow::Result<()> {
    // Watched as whoever the session acts as on the repository (ADR 29), which can read it.
    let credential = db::get_session(&state.db, pull.session_id)
        .await?
        .and_then(|session| {
            session
                .context()
                .repo_credential(&pull.repo)
                .map(str::to_owned)
        });
    sloppod_github::record_credential(credential.as_deref());
    let app = state
        .credentials
        .github_as(&pull.owner, credential.as_deref())
        .await?;
    let (owner, name) = pull
        .repo
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("not a repository: {}", pull.repo))?;
    let response = app
        .graphql(
            &pull.repo,
            STATUS,
            serde_json::json!({"owner": owner, "name": name, "number": pull.number}),
        )
        .await?;
    let before: Option<Seen> = pull
        .observed
        .clone()
        .and_then(|seen| serde_json::from_value(seen).ok());
    // An answer without errors but without the pull request either isn't an observation: read as one, it would say it
    // has no reviews or checks.
    let found = &response["data"]["repository"]["pullRequest"];
    if !found.is_object() {
        anyhow::bail!(
            "GitHub's answer has no pull request: {}",
            response["errors"]
        );
    }
    let now = observe(before.as_ref(), found);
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
        if let Err(e) = crate::board::pull_seen(&state.db, &state.hub, &*app, &seen).await {
            tracing::warn!(repo = %pull.repo, number = pull.number, error = ?e, "posting a pull request on the board");
        }
        // A merge isn't saved, which would end the watch, until the sessions sharing its files are told; the next poll
        // tries again.
        if now.state == "MERGED"
            && before
                .as_ref()
                .is_none_or(|before| before.state != "MERGED")
        {
            crate::board::merged(&state.db, &state.hub, &*app, &seen)
                .await
                .context("telling the sessions sharing a merged pull request's files")?;
        }
    }
    let mut changes = changes(&pull.repo, pull.number as u64, before.as_ref(), &now);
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
    if now.state == "MERGED"
        && before
            .as_ref()
            .is_none_or(|before| before.state != "MERGED")
    {
        match sloppod_work::follow::left_to_issues(&state.db, &pull.owner, &target, pull.session_id)
            .await
        {
            Ok(waiting) => changes.extend(waiting.iter().map(last_part)),
            Err(e) => {
                tracing::warn!(repo = %pull.repo, number = pull.number, error = ?e, "finding items left to their issues")
            }
        }
    }
    // Told before it's saved, so a restart in between doesn't lose it, and told once (ADR 38): it's queued only while
    // the claim is current, under a receipt for this change from what was seen before, so a worker that tells it again
    // after its claim lapsed, or after one that died before saving, has its copy dropped.
    if !changes.is_empty() {
        let texts: Vec<&str> = changes.iter().map(|c| c.text.as_str()).collect();
        let text = format!("sloppod: {}", texts.join(" "));
        let receipt = change_receipt(pull, claim, before.as_ref(), &now)?;
        let kept = if changes.iter().any(|c| c.act) {
            state.hub.notify_once(pull.session_id, text, &receipt).await
        } else {
            state
                .hub
                .notify_info_once(pull.session_id, text, &receipt)
                .await
        };
        if !kept {
            anyhow::bail!("its session's queue didn't keep what changed; told at the next check");
        }
    }
    if before.as_ref() != Some(&now) {
        save(&state.db, pull, claim, &now).await?;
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
        use sloppod_protocol::api::ProposalStatus;
        let s = sloppod_db::test_util::session(db, "dev").await;
        let payload = json!({"repo": "o/r"});
        let id = db::insert_proposal(db, s, "github.pr.create", ProposalStatus::Pending, &payload)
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
        save(&db, &pull, current, &merged).await.unwrap();
        assert!(
            save(&db, &pull, stale, &seen("FAILURE", "MERGEABLE", 0))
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
            async move { save_queue_once(db, session, queue, &receipt).await }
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
            save_queue_once(&db, pull.session_id, &queue, &again)
                .await
                .unwrap(),
            Saved::Kept
        );
    }
}
