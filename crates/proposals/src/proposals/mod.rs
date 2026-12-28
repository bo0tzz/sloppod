//! Proposals (ADR 3): the kinds an agent can propose, and proposing, deciding and carrying them out.

mod act_as;
mod acting;
mod code_review;
#[cfg(test)]
mod forgejo_tests;
mod grant_request;
mod issue_updates;
mod issues;
mod merge;
mod pull_request;
mod pull_request_updates;
mod repo_access;
mod report;
mod skill;
mod tag;
mod updates;

use std::collections::HashMap;
use std::sync::Arc;

use opentelemetry::KeyValue;
use serde_json::{Value, json};
use sloppod_contracts::forge::{Forge, is_hosted};
use sloppod_contracts::{
    BOT_ACCOUNT, Error, Followed, PERSONAL_ACCOUNT, ProposalKind, Repinned, RepoGrant, Result,
    SessionContext, operation,
};
use sloppod_protocol::api::{Proposal, ProposalStatus, ReviewPolicy};
use tracing::Instrument;
use uuid::Uuid;

pub use crate::github::names::session_branch;
use crate::github::{GitHubApp, StackWatch};
use crate::{AppState, db, events, lifecycle, reviews};
use sloppod_base::locks::{Held, LOCKS, Locks};
use sloppod_db::claims::{self, kinds};
use sloppod_db::executions;
use sloppod_db::notices::{Receipt, fingerprint};
use sloppod_db::outbox;

pub use act_as::ActAsOwner;
pub use acting::{Acting, acting_for};
pub use code_review::{CODE_REVIEW, CodeReview, started as code_review_started};
pub use grant_request::GrantRequest;
pub use issue_updates::IssueUpdates;
pub use issues::Issues;
pub use merge::{MERGE, Merge, Reapproving};
use pull_request::{Landing, Look, stack_layers};
pub use pull_request::{PullRequest, Stack};
pub use pull_request_updates::PullRequestUpdates;
pub use repo_access::{
    RepoAccess, effective_branches, grant_repo, grant_repo_as, repo_granted, repo_granted_as,
};
pub use report::{REPORT, Report};
pub use skill::ProposeSkill;
pub use sloppod_session::proposal_kinds::ProposalKinds;
pub use tag::{NEW_TAG_TOOL, NewTag, SessionTag};

fn err(e: impl std::fmt::Display) -> Error {
    Error::new(e.to_string())
}

/// The proposal kinds the runtime has.
/// `reserved_hosts` are the hosts the request policies handle, which no grant reaches directly.
pub fn builtin(
    db: &sqlx::PgPool,
    credentials: &Arc<crate::credentials::Credentials>,
    pushes: &Arc<dyn crate::github::PushLog>,
    reserved_hosts: Vec<String>,
    kube: Arc<sloppod_base::kube_access::KubeAccess>,
) -> ProposalKinds {
    let mut proposals = ProposalKinds::default();
    proposals.register(Arc::new(PullRequest::new(
        credentials.clone(),
        pushes.clone(),
    )));
    proposals.register(Arc::new(Stack::new(credentials.clone(), pushes.clone())));
    proposals.register(Arc::new(Issues::new(db.clone(), credentials.clone())));
    proposals.register(Arc::new(IssueUpdates::new(credentials.clone())));
    proposals.register(Arc::new(PullRequestUpdates::new(credentials.clone())));
    proposals.register(Arc::new(Merge::new(credentials.clone(), pushes.clone())));
    proposals.register(Arc::new(CodeReview::new(credentials.clone())));
    proposals.register(Arc::new(Report::new(db.clone(), credentials.clone())));
    proposals.register(Arc::new(RepoAccess::new(db.clone(), credentials.clone())));
    proposals.register(Arc::new(ActAsOwner::new(db.clone(), credentials.clone())));
    proposals.register(Arc::new(
        GrantRequest::new(db.clone(), credentials.clone(), reserved_hosts).with_kube(kube),
    ));
    proposals.register(Arc::new(SessionTag::adding(db.clone())));
    proposals.register(Arc::new(SessionTag::removing(db.clone())));
    proposals.register(Arc::new(NewTag::new(db.clone())));
    proposals.register(Arc::new(ProposeSkill::new(db.clone(), credentials.clone())));
    proposals.register(Arc::new(crate::work::agent::WorkPlan::new(db.clone())));
    proposals
}

/// The branch a pull request or report is from: the one named, if the session may push it there
/// ([`crate::github::names::may_push`]); else its own branch on `repo` ([`crate::github::names::own_branches`]): its
/// session branch, or where it names its branches, the one granted to it as new, if there's exactly one.
pub fn head_branch<'a>(
    session: &'a SessionContext,
    repo: &str,
    named: Option<&'a str>,
) -> Result<&'a str> {
    let names_branches = session.names_branches(repo);
    let Some(head) = named.map(str::trim).filter(|h| !h.is_empty()) else {
        return match crate::github::names::own_branches(session, repo).as_slice() {
            [only] => Ok(only),
            [] if names_branches => Err(Error::new(format!(
                "you name your own branches on {repo}, and none of yours is granted yet: ask for one with \
                 request_grant (`branch`, with {{\"repo\", \"branch\"}}), push your work to it, and name it as `head`"
            ))),
            [] => Err(Error::new(format!("this session has no branch on {repo}"))),
            several => Err(Error::new(format!(
                "say which branch with `head`: {}",
                several
                    .iter()
                    .map(|b| format!("`{b}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        };
    };
    // No branch a session may push is named under `refs/` (`names::is_branch_name`), so a name under `refs/heads/` is
    // one named as a full ref, never a branch of that literal name.
    let head = head.strip_prefix("refs/heads/").unwrap_or(head);
    if crate::github::names::may_push(session, repo, head).is_some() {
        return Ok(head);
    }
    match session.writable_repo_for(repo).and_then(|g| g.branch) {
        Some(own) => Err(Error::new(format!(
            "the branch has to be your session branch `{own}`, one named after it, like `{own}-<name>` where the \
             name has only letters, digits, `.`, `_` and `-`, or a branch granted to this session"
        ))),
        None if names_branches => Err(Error::new(format!(
            "the branch has to be one granted to this session on {repo}; ask for `{head}` with request_grant \
             (`branch`) first"
        ))),
        None => Err(Error::new(format!("this session can't push to {repo}"))),
    }
}

/// What a branch is compared with, or merged into, when a proposal names `base` (#373). A session branch the work
/// started from, the proposing session's own or the one it branched off, may be behind the repository's default
/// branch with nothing of its own, e.g. a parent's that wasn't brought up to date before it spawned a sub-session.
/// Compared with that, commits already on the default branch would show as the change's, so the default branch
/// stands in: compared from its merge base with the head, it shows the change alone. Any other base stays.
async fn current_base(
    forge: &dyn Forge,
    session: &SessionContext,
    repo: &str,
    base: String,
) -> Result<String> {
    let started_from = session.grants.iter().any(|g| {
        g.capability == sloppod_contracts::capability::REPO
            && g.param("repo")
                .is_some_and(|r| sloppod_contracts::same_repo(r, repo))
            && (g.param("branch") == Some(&base) || g.param("from") == Some(&base))
    });
    if !started_from {
        return Ok(base);
    }
    let default = forge.default_branch(repo).await.map_err(err)?;
    if base == default {
        return Ok(base);
    }
    match forge.compare(repo, &default, &base).await.map_err(err)? {
        Some(behind) if behind.ahead_by == 0 => Ok(default),
        _ => Ok(base),
    }
}

/// What a reviewer of a branch sees: the diff and commits from the base to the commit that was proposed, not
/// wherever the branch is now. Nothing for a payload without one.
async fn branch_detail(forge: &dyn Forge, payload: &Value) -> Result<Value> {
    let Some(head) = payload["head_sha"].as_str() else {
        return Ok(json!({}));
    };
    let comparison = forge
        .compare(
            payload["repo"].as_str().unwrap_or_default(),
            payload["base"].as_str().unwrap_or_default(),
            head,
        )
        .await
        .map_err(err)?
        .ok_or_else(|| {
            Error::new(format!(
                "branch {head} not found on {}; push it first",
                payload["repo"].as_str().unwrap_or_default()
            ))
        })?;
    Ok(json!({
        "diff": comparison.diff,
        "commits": comparison.commits.iter().map(|(sha, message)| json!({"sha": sha, "message": message})).collect::<Vec<_>>(),
    }))
}

/// The forge `repo` is on, read as whoever the session acts as there (ADR 29, ADR 40).
pub async fn forge_for(
    credentials: &crate::credentials::Credentials,
    session: &SessionContext,
    repo: &str,
) -> Result<Arc<dyn Forge>> {
    let credential = session.repo_credential(repo);
    crate::github::record_credential(credential);
    credentials
        .forge_for(&session.owner, repo, credential)
        .await
        .map_err(|e| Error::new(e.to_string()))
}

/// The client a proposal reads and acts with on `repo` (ADR 29): the identity the session's grant of `repo` names, or
/// the GitHub App. Every proposal kind gets its client here. A repository that isn't on GitHub is refused: GitHub is
/// never asked about one (ADR 40).
pub async fn github_for(
    credentials: &crate::credentials::Credentials,
    session: &SessionContext,
    repo: &str,
) -> Result<Arc<GitHubApp>> {
    if is_hosted(repo) {
        return Err(Error::new(format!(
            "{repo} is on a Forgejo, and sloppod can't do this on a Forgejo yet"
        )));
    }
    let credential = session.repo_credential(repo);
    crate::github::record_credential(credential);
    credentials
        .github_as(&session.owner, credential)
        .await
        .map_err(|e| Error::new(e.to_string()))
}

pub use crate::github::names::proposal_marker as marker;

/// Whether a proposal is being carried out for the first time, or after an attempt whose outcome isn't known
/// (ADR 38): then a kind whose creates GitHub would repeat looks for what its marks say it made, and creates nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Attempt {
    First,
    AfterUncertain,
}

/// Why something GitHub would create twice wasn't created after an uncertain attempt, and nothing carrying its mark
/// was found: `what` may have been done, e.g. "it may have been filed".
pub(crate) fn may_have_been(what: &str) -> String {
    format!(
        "{what} already, by an attempt that was cut off before its outcome was recorded, so it isn't tried again; \
         check, and propose it again if it's missing"
    )
}

/// `text` with `marker` under it, out of sight in rendered Markdown.
pub(crate) fn marked(text: &str, marker: &str) -> String {
    if text.trim().is_empty() {
        marker.to_owned()
    } else {
        format!("{text}\n\n{marker}")
    }
}

/// From when to look for what a proposal put on GitHub: an hour before it was made, for clocks that disagree.
/// Proposal ids are UUIDv7, so they say when; any other id looks from the start.
pub(crate) fn made_since(proposal: Uuid) -> chrono::DateTime<chrono::Utc> {
    proposal
        .get_timestamp()
        .and_then(|at| {
            let (secs, _) = at.to_unix();
            chrono::DateTime::from_timestamp(i64::try_from(secs).ok()?, 0)
        })
        .map(|at| at - chrono::Duration::hours(1))
        .unwrap_or_default()
}

/// Prepares a proposal's payload from the agent's arguments, for its first round and every later one: the kind's own
/// preparation, under the session's `acting_span`, plus `as`, who it acts as (ADR 29), which is shown wherever it's
/// reviewed and held to when it's carried out.
pub async fn prepared(
    kind: &dyn ProposalKind,
    session: &SessionContext,
    arguments: Value,
) -> Result<Value> {
    let span = crate::github::acting_span(&session.session_id, None);
    let payload = kind.prepare(session, arguments).instrument(span).await?;
    Ok(acting_as(kind, session, payload))
}

/// A prepared payload with `as`, who it acts as, and on a Forgejo whose `account` that is, a bot's or a person's.
fn acting_as(kind: &dyn ProposalKind, session: &SessionContext, mut payload: Value) -> Value {
    if let Some(repo) = kind.target(&payload)
        && let Some(login) = session.repo_acting_as(&repo)
    {
        payload["as"] = json!(login);
        if is_hosted(&repo) {
            payload["account"] = json!(if session.repo_as_person(&repo) {
                PERSONAL_ACCOUNT
            } else {
                BOT_ACCOUNT
            });
        }
    }
    payload
}

/// A proposal's payload prepared again after following what moved under it (`ProposalKind::follow`), with what
/// happened; `None` while nothing moved.
pub async fn followed(
    kind: &dyn ProposalKind,
    session: &SessionContext,
    payload: &Value,
) -> Result<Option<(Value, Followed)>> {
    let span = crate::github::acting_span(&session.session_id, None);
    let Some(followed) = kind.follow(session, payload).instrument(span).await? else {
        return Ok(None);
    };
    let payload = acting_as(kind, session, followed.payload.clone());
    Ok(Some((payload, followed)))
}

/// What moved under a proposal in review while its round ran, as a verdict that would send it on comes in.
pub enum MovedDuringRound {
    /// Nothing: it's still what was reviewed.
    No,
    /// Its base merged and it was followed onto where that went, with its change, by fingerprint, still the one
    /// reviewed: the verdict holds, on this payload (ADR 24).
    SameChange(Value),
    /// Something the verdict didn't see: a base that merged with the change now different, branches out of step, or a
    /// push. What happened, for its author.
    Moved(String),
}

/// Whether a proposal follows its branch while it waits (`pushed_to`), so an approval of it says which `version` it saw.
pub fn follows_its_branch(state: &AppState, row: &db::ProposalRow) -> bool {
    state
        .proposals
        .get(&row.kind)
        .is_some_and(|kind| kind.outward() && kind.review_subject(&row.payload).is_some())
}

/// Whether the session still acts on a proposal's repository as the proposal said it would. Who a proposal acts as is
/// fixed when it's proposed (ADR 29), so one whose session acts as someone else there now isn't followed, under either
/// identity: it's left to fail at approval, as it would have before following anything.
fn acts_as_proposed(kind: &dyn ProposalKind, session: &SessionContext, payload: &Value) -> bool {
    same_identity(session, kind.target(payload).as_deref(), payload).is_ok()
}

/// Looks for what moved under a proposal in review while its round ran: its base merged (followed as an undecided
/// proposal's is, which can merge the new base into its branch, so it's asked under the proposal's lock), its branches
/// moved out of step, or its author pushed.
pub async fn moved_during_round(
    kind: &dyn ProposalKind,
    session: &SessionContext,
    payload: &Value,
) -> Result<MovedDuringRound> {
    if !acts_as_proposed(kind, session, payload) {
        return Ok(MovedDuringRound::No);
    }
    if let Some((followed_payload, followed)) = followed(kind, session, payload).await? {
        return Ok(match followed {
            Followed {
                held: Some(why), ..
            } => MovedDuringRound::Moved(why),
            Followed {
                same_change: true,
                conflict: None,
                ..
            } => MovedDuringRound::SameChange(followed_payload),
            Followed { note, .. } => MovedDuringRound::Moved(note),
        });
    }
    Ok(match pushed_to(kind, session, payload).await? {
        Some((_, followed)) => MovedDuringRound::Moved(followed.note),
        None => MovedDuringRound::No,
    })
}

/// A proposal of a branch, prepared again on where its branch is now once its author pushed to it: approved as it was,
/// it would fail to open. Asked of one that's pending, and of one in review as its verdict comes in; one with changes
/// requested is left to its author's `request_review`, which pins it again anyway. One that can't be pinned as its
/// branches are now, for its author to fix (`Repinned::Held`), comes back held, on its old pins.
pub async fn pushed_to(
    kind: &dyn ProposalKind,
    session: &SessionContext,
    payload: &Value,
) -> Result<Option<(Value, Followed)>> {
    let Some(before) = kind.review_subject(payload).filter(|_| kind.outward()) else {
        return Ok(None);
    };
    if !acts_as_proposed(kind, session, payload) {
        return Ok(None);
    }
    let span = crate::github::acting_span(&session.session_id, None);
    let prepared = match kind
        .prepare_again(session, payload.clone())
        .instrument(span)
        .await?
    {
        Repinned::Pinned(prepared) => acting_as(kind, session, prepared),
        Repinned::Held(why) => {
            return Ok(Some((
                payload.clone(),
                Followed {
                    payload: payload.clone(),
                    note: why.clone(),
                    same_change: false,
                    conflict: None,
                    held: Some(why),
                },
            )));
        }
    };
    if prepared == *payload {
        return Ok(None);
    }
    let note = match kind.review_subject(&prepared) {
        Some(after) if after.head_sha != before.head_sha => format!(
            "`{}` moved from {:.7} to {:.7}",
            after.head, before.head_sha, after.head_sha
        ),
        _ => "its branches moved".to_owned(),
    };
    Ok(Some((
        prepared.clone(),
        Followed {
            payload: prepared,
            note,
            same_change: false,
            conflict: None,
            held: None,
        },
    )))
}

/// How often undecided proposals are checked for what moved under them.
const FOLLOW_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Keeps undecided proposals on what they were prepared against as that moves by itself (#141), e.g. a pull request
/// on a branch that merged: approving it as it was would fail. A proposal is looked at again at GitHub's delivery
/// about its repository (#204), and polled every minute, or every five once that repository's deliveries arrive.
pub async fn follow_undecided(state: AppState) {
    let mut every = tokio::time::interval(FOLLOW_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut deliveries = state.github_events.listen();
    let mut followed: HashMap<Uuid, std::time::Instant> = HashMap::new();
    loop {
        let hints = tokio::select! {
            _ = every.tick() => None,
            first = deliveries.first() => Some(deliveries.gather(first).await),
        };
        // One replica reads GitHub for all of them (ADR 38); every one hears the deliveries, so the holder acts on them.
        if sloppod_db::jobs::Lease::take(
            &state.db,
            state.replica,
            sloppod_db::jobs::Job::UndecidedProposals,
        )
        .await
        .is_none()
        {
            continue;
        }
        let proposals = match db::undecided_proposals(&state.db).await {
            Ok(proposals) => proposals,
            Err(e) => {
                tracing::warn!(error = %e, "listing undecided proposals");
                continue;
            }
        };
        followed.retain(|id, _| proposals.iter().any(|p| p.id == *id));
        for proposal in proposals {
            let repo = proposal.payload["repo"].as_str().unwrap_or_default();
            if !state.github_events.due(
                hints.as_ref(),
                repo,
                None,
                followed.get(&proposal.id).copied(),
                FOLLOW_EVERY,
            ) {
                continue;
            }
            followed.insert(proposal.id, std::time::Instant::now());
            if let Err(e) = follow(&state, &proposal).await {
                tracing::debug!(proposal = %proposal.id, error = %e, "following what moved under a proposal");
            }
            if let Err(e) = withdraw_if_conflicting(&state, &proposal).await {
                tracing::debug!(proposal = %proposal.id, error = %e, "checking a proposal for conflicts");
            }
            if let Err(e) = withdraw_if_stale(&state, &proposal).await {
                tracing::debug!(proposal = %proposal.id, error = %e, "checking a proposal is still what it acts on");
            }
        }
    }
}

/// Follows what moved under one undecided proposal. One that was reviewed and waits for the user is held for its author,
/// with changes requested, once its change isn't the one reviewed any more; one with changes requested already is. Their
/// `request_review` says which version they mean, and starts its round.
pub async fn follow(state: &AppState, proposal: &db::ProposalRow) -> anyhow::Result<()> {
    let Some(kind) = state.proposals.get(&proposal.kind).cloned() else {
        return Ok(());
    };
    let Some(session) = db::get_session(&state.db, proposal.session_id).await? else {
        return Ok(());
    };
    // Under the proposal's lock, and only while it's undecided: following can write to GitHub (a merge commit on its
    // branch), which a proposal withdrawn meanwhile mustn't get.
    let context = session.context();
    let kind_ref = kind.as_ref();
    // A base it moved onto that doesn't merge with it: it's withdrawn instead (#535).
    let conflict = std::sync::Mutex::new(None);
    let conflict_ref = &conflict;
    let followed_up = db::follow_while_undecided(&state.db, proposal.id, |current| async move {
        if !acts_as_proposed(kind_ref, &context, &current.payload) {
            return Ok(None);
        }
        let (moved, pushed) = match followed(kind_ref, &context, &current.payload)
            .await
            .map_err(|e| anyhow::anyhow!(e.0))?
        {
            None if current.status == ProposalStatus::Pending => (
                pushed_to(kind_ref, &context, &current.payload)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.0))?,
                true,
            ),
            moved => (moved, false),
        };
        let Some((payload, followed)) = moved else {
            return Ok(None);
        };
        if let Some(found) = followed.conflict {
            let base = payload["base"].as_str().unwrap_or_default().to_owned();
            *conflict_ref.lock().unwrap() = Some((base, found));
            return Ok(None);
        }
        // Held for its author, as changes requested are: one they're already on is left to their `request_review`.
        if followed.held.is_some() {
            return Ok((current.status == ProposalStatus::Pending).then(|| {
                (
                    ProposalStatus::ChangesRequested,
                    current.payload.clone(),
                    (followed, false),
                )
            }));
        }
        let reviewed = !db::reviews(&state.db, current.id).await?.is_empty();
        let held = kind_ref.review_subject(&payload).is_some()
            && held_for_author(current.status, followed.same_change, reviewed)
            && reviews::available(state, &session.owner).await?;
        // Held after a push, it keeps the pins reviewed (nothing was written to GitHub to follow it), so its author's
        // `request_review` finds what moved since, in any branch of a stack; a base it followed is kept followed.
        let (to, payload) = match (held, pushed) {
            (true, true) => (ProposalStatus::ChangesRequested, current.payload.clone()),
            (true, false) => (ProposalStatus::ChangesRequested, payload),
            (false, _) => (current.status, payload),
        };
        Ok(Some((to, payload, (followed, held))))
    })
    .await?;
    if let Some((base, found)) = conflict.into_inner().unwrap() {
        if let Some(notice) = withdraw_for_conflict(state, proposal.id, &base, found).await? {
            state.hub.notify(proposal.session_id, notice).await;
        }
        return Ok(());
    }
    let Some((row, was, (followed, held))) = followed_up else {
        // Decided, withdrawn or sent to another round meanwhile, or nothing moved.
        return Ok(());
    };
    state.hub.broadcast_proposal(&row.to_api());
    if let Some(why) = &followed.held {
        let notice = format!(
            "sloppod: your proposal {} ({}) can't follow its branches: {why}. It's held from the user, with changes \
             requested, until you do, then call `request_review` with its id.",
            row.id,
            kind.summary(&row.payload)
        );
        state.hub.notify(proposal.session_id, notice).await;
        return Ok(());
    }
    if held {
        let notice = held_notice(row.id, &kind.summary(&row.payload), &followed.note);
        state.hub.notify(proposal.session_id, notice).await;
        return Ok(());
    }
    // Read later, maybe after the session withdrew it: it says what happened, not what the proposal is now.
    let next = if was == ProposalStatus::ChangesRequested {
        " Your next `request_review` reviews it as it is now, or after the last review round sends it to the user as it is."
    } else {
        " Unless you withdrew it since, it still waits for the user: there's nothing to propose again."
    };
    state
        .hub
        .notify_info(
            proposal.session_id,
            format!(
                "sloppod: your proposal {} ({}) moved: {}.{next}",
                row.id,
                kind.summary(&row.payload),
                followed.note
            ),
        )
        .await;
    Ok(())
}

/// What the author of a reviewed proposal that waited for the user is told once its change moved. It's held from the
/// user until they say which version they mean: a review round, and the user's attention, for every push of a change
/// still in the works was what made a proposal flip in and out of the user's list.
fn held_notice(id: Uuid, summary: &str, note: &str) -> String {
    format!(
        "sloppod: your proposal {id} ({summary}) moved: {note}. The user sees only a version you said you mean, so \
         it's held from them with changes requested. Once its branch holds that version, call `request_review` with \
         its id (with an `update` if the title or description no longer fit): it reviews it, or after the last review \
         round sends it to the user as it is. Don't withdraw it or propose it again."
    )
}

/// Withdraws an undecided proposal whose change no longer merges cleanly into what it's proposed onto (#535): approved,
/// it would open already conflicting, and the resolution, unreviewed, would need merging by hand. Checked under the
/// proposal's lock, so a decision made at the same moment wins.
pub async fn withdraw_if_conflicting(
    state: &AppState,
    proposal: &db::ProposalRow,
) -> anyhow::Result<()> {
    let Some(kind) = state.proposals.get(&proposal.kind).cloned() else {
        return Ok(());
    };
    let Some(session) = db::get_session(&state.db, proposal.session_id).await? else {
        return Ok(());
    };
    let context = session.context();
    let withdrawn = db::withdraw_while_undecided(&state.db, proposal.id, |current| async move {
        kind.conflict(&context, &current.payload)
            .await
            .map_err(|e| anyhow::anyhow!(e.0))
    })
    .await?;
    if let Some(row) = withdrawn {
        let base = row.payload["base"].as_str().unwrap_or_default();
        let notice = withdrawn_for_conflict(state, &row, base).await;
        state.hub.notify(row.session_id, notice).await;
    }
    Ok(())
}

/// Withdraws undecided proposal `id` for `conflict`, found while following what moved under it onto `base`; what to
/// tell its session, if it was still undecided.
pub async fn withdraw_for_conflict(
    state: &AppState,
    id: Uuid,
    base: &str,
    conflict: String,
) -> anyhow::Result<Option<String>> {
    let withdrawn =
        db::withdraw_while_undecided(&state.db, id, |_| async move { Ok(Some(conflict)) }).await?;
    Ok(match withdrawn {
        Some(row) => Some(withdrawn_for_conflict(state, &row, base).await),
        None => None,
    })
}

/// What follows a withdrawal for a conflict with `base`, and what to tell the session.
async fn withdrawn_for_conflict(state: &AppState, row: &db::ProposalRow, base: &str) -> String {
    withdrawn(state, row).await;
    let summary = state
        .proposals
        .get(&row.kind)
        .map_or_else(|| row.kind.clone(), |kind| kind.summary(&row.payload));
    let conflict = row.reason.as_deref().unwrap_or_default();
    conflict_notice(row.id, &summary, base, conflict)
}

/// What a session is told when its proposal was withdrawn for conflicting with `base`: plainly that it's gone, so it
/// doesn't wait on it, and what to do instead.
fn conflict_notice(id: Uuid, summary: &str, base: &str, conflict: &str) -> String {
    format!(
        "sloppod: your proposal {id} ({summary}) was withdrawn: {conflict}, so it couldn't open cleanly. It's gone, and \
         nothing waits on it. Merge `{base}` into your branch, resolve the conflict, push, and propose it again (onto \
         `{base}`); the resolution is reviewed with the rest of the change."
    )
}

/// What follows a proposal's withdrawal, by its session or by sloppod: the UI hears, the work items linking it move,
/// and its reviewer, if it had one, is done.
pub async fn withdrawn(state: &AppState, row: &db::ProposalRow) {
    state.hub.broadcast_proposal(&row.to_api());
    crate::work::follow::proposal_moved(&state.db, row.id).await;
    if let Some(review) = row.review_session_id {
        reviews::finish(state, review);
    }
}

/// Withdraws an undecided proposal that can't be carried out as it would be approved any more
/// (`ProposalKind::stale`), and tells its session: the user isn't shown a proposal certain to fail. Checked under the
/// proposal's lock, so a decision made at the same moment wins. The proposal as withdrawn, if it was.
pub async fn withdraw_if_stale(
    state: &AppState,
    proposal: &db::ProposalRow,
) -> anyhow::Result<Option<db::ProposalRow>> {
    let Some(row) = withdraw_stale(&state.db, &state.proposals, proposal).await? else {
        return Ok(None);
    };
    withdrawn(state, &row).await;
    let summary = state
        .proposals
        .get(&row.kind)
        .map_or_else(|| row.kind.clone(), |kind| kind.summary(&row.payload));
    let why = row.reason.as_deref().unwrap_or_default();
    state
        .hub
        .notify(row.session_id, stale_notice(row.id, &summary, why))
        .await;
    Ok(Some(row))
}

/// Withdraws the undecided proposals marking work item `item` unattended that its description changed under, once it
/// was edited (or an edit undone): each approves the description it was proposed for.
pub async fn withdraw_stale_marks(state: &AppState, item: Uuid) {
    let marks = db::undecided_proposals_containing(
        &state.db,
        crate::work::agent::PLAN_KIND,
        &crate::work::agent::marking(item),
    )
    .await;
    match marks {
        Ok(marks) => {
            for mark in marks {
                if let Err(e) = withdraw_if_stale(state, &mark).await {
                    tracing::warn!(proposal = %mark.id, error = %e, "withdrawing a stale mark");
                }
            }
        }
        Err(e) => tracing::warn!(%item, error = %e, "listing an item's pending marks"),
    }
}

/// The database half of `withdraw_if_stale`: the proposal as withdrawn, with why as its reason, if it was stale.
async fn withdraw_stale(
    db: &sqlx::PgPool,
    kinds: &ProposalKinds,
    proposal: &db::ProposalRow,
) -> anyhow::Result<Option<db::ProposalRow>> {
    let Some(kind) = kinds.get(&proposal.kind).cloned() else {
        return Ok(None);
    };
    let Some(session) = db::get_session(db, proposal.session_id).await? else {
        return Ok(None);
    };
    let context = session.context();
    db::withdraw_while_undecided(db, proposal.id, |current| async move {
        kind.stale(&context, &current.payload)
            .await
            .map_err(|e| anyhow::anyhow!(e.0))
    })
    .await
}

/// What a session is told when sloppod withdrew its proposal as stale: that it's gone, so it doesn't wait on it.
fn stale_notice(id: Uuid, summary: &str, why: &str) -> String {
    format!(
        "sloppod: your proposal {id} ({summary}) was withdrawn: {why}, so approving it would only have failed. It's \
         gone, and nothing waits on it: propose it again for things as they are now if it still applies."
    )
}

/// Whether a proposal that moved is held for its author: one that was reviewed and waits for the user, if its change
/// isn't the one reviewed any more. One with changes requested already is.
fn held_for_author(status: ProposalStatus, same_change: bool, reviewed: bool) -> bool {
    status == ProposalStatus::Pending && reviewed && !same_change
}

/// An outward proposal on a repository whose grant doesn't cover proposing is refused: a sub-session's inherited grant
/// of a repository its parent acts on as the user covers reading it and pushing the child's own branches (ADR 29), and
/// proposals there are the parent's to make.
fn may_propose(
    session: &SessionContext,
    kind: &dyn ProposalKind,
    target: Option<&str>,
) -> Result<()> {
    match target {
        Some(repo)
            if kind.outward()
                && session.repo_limited(repo)
                && !session.repo_covers(repo, operation::PROPOSE) =>
        {
            Err(Error::new(format!(
                "this session acts on {repo} as {} only to read it and push its own branches, as inherited from its \
                 parent session; proposals there are the parent's to make. Push your branch and report it with \
                 report_done, and your parent proposes it",
                session.repo_acting_as(repo).unwrap_or("the user")
            )))
        }
        _ => Ok(()),
    }
}

/// A proposal is carried out as whoever it said it would act as when it was approved (`as` in its payload, or the
/// App): if the session's grant of its repository changed identity since, nothing is done.
fn same_identity(session: &SessionContext, target: Option<&str>, payload: &Value) -> Result<()> {
    let now = target.and_then(|repo| session.repo_acting_as(repo));
    let proposed = payload["as"].as_str();
    if now == proposed {
        return Ok(());
    }
    let who = |login: Option<&str>| login.map_or("the GitHub App".to_owned(), str::to_owned);
    Err(Error::new(format!(
        "it was proposed to act as {}, but the session now acts as {} there, so nothing was done; propose it again",
        who(proposed),
        who(now)
    )))
}

/// How a refusal for a repository the session can't push to ends: what to do about it, if anything.
fn next_step(session: &SessionContext) -> String {
    session.role.repo_next_step()
}

/// The repository a pull request or issue is for: the one named, or the only one the session can push to.
pub fn target_repo<'a>(session: &'a SessionContext, named: Option<&str>) -> Result<RepoGrant<'a>> {
    if let Some(repo) = named {
        return session.writable_repo_for(repo).ok_or_else(|| {
            Error::new(format!(
                "this session can't push to {repo}{}",
                next_step(session)
            ))
        });
    }
    let writable: Vec<RepoGrant> = session.writable_repos().collect();
    match writable.as_slice() {
        [] => Err(Error::new(format!(
            "this session can't push to any repository{}",
            next_step(session)
        ))),
        [only] => Ok(only.clone()),
        several => Err(Error::new(format!(
            "this session can push to {}; say which one with `repo`",
            several
                .iter()
                .map(|g| g.repo)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Creates a proposal from an agent's tool call. With `review`, another model reviews it first (ADR 24).
/// `trace_parent` is the span it's made in, which its review rounds' spans go under (#487).
pub async fn propose(
    state: &AppState,
    session_id: Uuid,
    tool: &str,
    arguments: Value,
    trace_parent: Option<String>,
) -> std::result::Result<Proposal, String> {
    let kind = state
        .proposals
        .by_tool(tool)
        .ok_or_else(|| format!("unknown tool {tool}"))?
        .clone();
    let session = db::get_session(&state.db, session_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("unknown session")?;
    // The session's policy covers every kind that can be reviewed; asking for a review of one that can't is an
    // error, as is asking when the owner has no login for the reviewer. Under the policy those just skip review.
    let asked = arguments["review"].as_bool() == Some(true) || kind.is_review();
    // A sub-session's passed report whose review this one carries over (#247).
    let from_sub_session = arguments["from_sub_session"].as_str().map(str::to_owned);
    let payload = prepared(kind.as_ref(), &session.context(), arguments)
        .await
        .map_err(|e| e.0)?;
    file(
        state,
        &session,
        kind,
        payload,
        asked,
        from_sub_session,
        trace_parent,
    )
    .await
}

/// Creates a proposal of `kind` from a payload the runtime prepared itself rather than from an agent's arguments.
/// It isn't reviewed, and goes to the user or a standing approval like any other.
pub async fn propose_prepared(
    state: &AppState,
    session_id: Uuid,
    kind: &str,
    payload: Value,
    trace_parent: Option<String>,
) -> std::result::Result<Proposal, String> {
    let kind = state
        .proposals
        .get(kind)
        .ok_or_else(|| format!("unknown proposal kind {kind}"))?
        .clone();
    let session = db::get_session(&state.db, session_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("unknown session")?;
    let payload = acting_as(kind.as_ref(), &session.context(), payload);
    file(state, &session, kind, payload, false, None, trace_parent).await
}

/// Files a prepared proposal: into review when it's asked for or the session's policy requires one, else to settle.
async fn file(
    state: &AppState,
    session: &db::SessionRow,
    kind: Arc<dyn ProposalKind>,
    payload: Value,
    asked: bool,
    from_sub_session: Option<String>,
    trace_parent: Option<String>,
) -> std::result::Result<Proposal, String> {
    let session_id = session.id;
    let required = session.review == ReviewPolicy::Required;
    let context = session.context();
    may_propose(&context, kind.as_ref(), kind.target(&payload).as_deref()).map_err(|e| e.0)?;
    let mut subject = kind.review_subject(&payload).filter(|_| asked || required);
    // Why a proposal that was to be reviewed isn't, for its card.
    let mut unreviewed = None;
    if asked && subject.is_none() {
        return Err("proposals of this kind aren't reviewed; propose it without review".into());
    }
    if subject.is_some()
        && !reviews::available(state, &session.owner)
            .await
            .map_err(|e| e.to_string())?
    {
        if kind.is_review() {
            return Err(
                "reviews need a ChatGPT login in sloppod's settings, which the user hasn't added"
                    .into(),
            );
        }
        if asked {
            return Err(
                "reviews need a ChatGPT login in sloppod's settings, which the user hasn't added; \
                        propose it without review"
                    .into(),
            );
        }
        unreviewed = Some(
            "this session's review policy asks for a review, but there's no ChatGPT login in Settings to run it",
        );
        subject = None;
    }
    let carried = match (&from_sub_session, &subject) {
        (Some(child), Some(subject)) => {
            reviews::carried_over(state, session, child, subject).await?
        }
        (Some(_), None) => {
            return Err(
                "`from_sub_session` carries a review over, so this proposal needs one: add `review: true`".into(),
            );
        }
        (None, _) => None,
    };
    let status = if subject.is_some() {
        ProposalStatus::InReview
    } else {
        ProposalStatus::Pending
    };
    let row = db::insert_proposal_unreviewed(
        &state.db,
        session_id,
        &kind.kind(),
        status,
        &payload,
        unreviewed,
    )
    .await
    .map_err(|e| e.to_string())?;
    if let Some(trace_parent) = &trace_parent
        && let Err(e) = db::set_proposal_trace(&state.db, row.id, trace_parent).await
    {
        tracing::warn!(proposal = %row.id, error = %e, "keeping the span a proposal was made in");
    }
    if !crate::board::proposed_branches(&row.kind, &payload).is_empty() {
        let (state, session, kind, payload) = (
            state.clone(),
            session.clone(),
            row.kind.clone(),
            payload.clone(),
        );
        tokio::spawn(
            async move { crate::board::proposed(&state, &session, &kind, &payload).await },
        );
    }
    let proposal = row.to_api();
    state.hub.broadcast_proposal(&proposal);
    state.events.emit(
        session_id,
        events::proposal_made(row.id, &row.kind, subject.is_some()),
    );
    let Some(subject) = subject else {
        return settle(state, session, kind.as_ref(), proposal, None)
            .await
            .map_err(|e| e.to_string());
    };
    if let Err(e) = reviews::start(state, &row, &subject, None, carried.as_ref(), None).await {
        tracing::warn!(proposal = %row.id, error = %e, "starting a review");
        let reason = format!("the review couldn't start ({e})");
        let row = db::send_on_unreviewed(&state.db, row.id, &reason)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the proposal changed meanwhile")?;
        state.hub.broadcast_proposal(&row.to_api());
        if !kind.outward() {
            settle(
                state,
                session,
                kind.as_ref(),
                row.to_api(),
                Some(json!({"verdict": "stalled", "reason": reason})),
            )
            .await
            .map_err(|e| e.to_string())?;
            if kind.is_review() {
                return Err(format!("the review couldn't start ({e}); try again later"));
            }
            return Err(format!(
                "the review couldn't start ({e}), so proposal {} is being carried out without one",
                row.id
            ));
        }
        return Err(format!(
            "the review couldn't start ({e}), so proposal {} went to the user without one",
            row.id
        ));
    }
    Ok(proposal)
}

/// What happens to a proposal once it's out of review, or wasn't reviewed: `review` is how its review ended,
/// `{verdict: "pass" | "changes" | "stalled", summary?, findings?}`. One that isn't outward is carried out, with the
/// review's outcome added. Otherwise a standing approval may approve it, but only one that passed review or wasn't
/// reviewed (ADR 24); the rest wait for the user.
pub async fn settle(
    state: &AppState,
    session: &db::SessionRow,
    kind: &dyn ProposalKind,
    proposal: Proposal,
    review: Option<Value>,
) -> anyhow::Result<Proposal> {
    if !kind.outward() {
        let edits = review.map_or_else(|| json!({}), |review| json!({"review": review}));
        return match decide(
            state,
            proposal.id,
            Verdict::Approve { edits, seen: None },
            &session.owner,
            "sloppod",
            None,
        )
        .await
        {
            Ok(Some(approved)) => Ok(approved),
            Ok(None) | Err(DecideError::Decided) => Ok(proposal),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        };
    }
    if review.is_some_and(|review| review["verdict"] != "pass") {
        return Ok(proposal);
    }
    apply_standing_approval(state, session, kind, proposal).await
}

/// Approves a proposal that's waiting for a human when one of the owner's standing approvals covers it.
async fn apply_standing_approval(
    state: &AppState,
    session: &db::SessionRow,
    kind: &dyn ProposalKind,
    proposal: Proposal,
) -> anyhow::Result<Proposal> {
    if !kind.standing_approvable() || !kind.standing_approves(&proposal.payload) {
        return Ok(proposal);
    }
    let standing = db::matching_standing_approval(
        &state.db,
        &session.owner,
        &kind.kind(),
        kind.target(&proposal.payload).as_deref(),
        session.id,
    )
    .await?;
    let Some(standing) = standing else {
        return Ok(proposal);
    };
    // A change touching a path it leaves out waits for the owner, as does one whose files can't be read now.
    if !standing.excluded_paths.is_empty() {
        let touched = kind
            .touched_paths(&session.context(), &proposal.payload)
            .await;
        let left_out = match &touched {
            Ok(Some(paths)) => paths
                .iter()
                .any(|path| leaves_out(&standing.excluded_paths, path)),
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(proposal = %proposal.id, error = %e, "reading what a proposal touches");
                true
            }
        };
        if left_out {
            return Ok(proposal);
        }
    }
    let decided_by = format!("standing-approval:{}", standing.id);
    match decide(
        state,
        proposal.id,
        Verdict::Approve {
            edits: standing.edits,
            seen: proposal.version.clone(),
        },
        &session.owner,
        &decided_by,
        None,
    )
    .await
    {
        Ok(Some(approved)) => Ok(approved),
        // Left for a human to review, like any other proposal.
        Ok(None) | Err(_) => Ok(proposal),
    }
}

/// Whether a standing approval leaving out `excluded` leaves out `path`: one that ends in `/` is a directory and
/// leaves out everything in it; another leaves out that file, or everything in it if it's a directory.
pub fn leaves_out(excluded: &[String], path: &str) -> bool {
    excluded
        .iter()
        .any(|pattern| match pattern.strip_suffix('/') {
            Some(dir) => path.starts_with(pattern) || path == dir,
            None => {
                path == pattern
                    || path
                        .strip_prefix(pattern.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        })
}

/// Paths for a standing approval to leave out, as the owner wrote them: trimmed, relative to the repository's root,
/// each once.
pub fn clean_excluded_paths(paths: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut clean: Vec<String> = Vec::new();
    for path in paths {
        let path = path.trim().trim_start_matches("./");
        if path.is_empty() {
            continue;
        }
        if path.starts_with('/') || path.split('/').any(|part| part == "..") {
            return Err(format!(
                "{path} isn't a path in the repository; give one like docs/adr/"
            ));
        }
        if !clean.iter().any(|p| p == path) {
            clean.push(path.to_owned());
        }
    }
    Ok(clean)
}

pub enum Verdict {
    /// `seen`: the proposal's `version` as it was shown, when the approval is to apply only to that.
    Approve { edits: Value, seen: Option<String> },
    /// `comments`: the user's line comments on a change, unchecked, on its `version` `seen`, which they need.
    Reject {
        reason: Option<String>,
        comments: Vec<Value>,
        seen: Option<String>,
    },
}

/// Why a decision wasn't recorded.
#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    /// The edits don't apply to the proposal.
    #[error("{0}")]
    Invalid(String),
    #[error("the proposal was already decided")]
    Decided,
    /// It followed its branch since it was shown (or since a standing approval matched it), so it isn't what was
    /// decided on.
    #[error("the proposal changed since it was shown: its branch moved, so look at it again")]
    Moved,
    /// It can't be carried out as approved any more (`ProposalKind::stale`), so it was withdrawn.
    #[error("the proposal was withdrawn: {0}, so approving it would only have failed")]
    Stale(String),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

impl From<sqlx::Error> for DecideError {
    fn from(e: sqlx::Error) -> Self {
        DecideError::Failed(e.into())
    }
}

/// A proposal, if its session belongs to `owner`.
pub async fn owned_proposal(
    state: &AppState,
    id: Uuid,
    owner: &str,
) -> anyhow::Result<Option<db::ProposalRow>> {
    let Some(row) = db::get_proposal(&state.db, id).await? else {
        return Ok(None);
    };
    Ok(db::owned_session(&state.db, row.session_id, owner)
        .await?
        .map(|_| row))
}

/// Records a decision on one of `owner`'s proposals, made by `decided_by` (the user, or a standing approval), in
/// `request`, the span of the request that made it: carrying out an approval links to it.
pub async fn decide(
    state: &AppState,
    id: Uuid,
    verdict: Verdict,
    owner: &str,
    decided_by: &str,
    request: Option<opentelemetry::trace::SpanContext>,
) -> std::result::Result<Option<Proposal>, DecideError> {
    let Some(row) = owned_proposal(state, id, owner).await? else {
        return Ok(None);
    };
    let kind = state
        .proposals
        .get(&row.kind)
        .ok_or_else(|| anyhow::anyhow!("no executor for {}", row.kind))?;
    // An approval holds to the payload it was made on, which an undecided proposal following its branch changes; a
    // rejection stands whatever it moved to, and leaves it as it is, unless it carries comments on the lines it had.
    let change = follows_its_branch(state, &row) && row.kind != MERGE;
    let mut rejected_comments = Vec::new();
    let (status, payload, reason, was) = match verdict {
        Verdict::Approve { edits, seen } => {
            if seen.is_some_and(|seen| seen != db::proposal_version(&row.payload)) {
                return Err(if row.status == ProposalStatus::Pending {
                    DecideError::Moved
                } else {
                    DecideError::Decided
                });
            }
            // Withdrawn already once it went stale, unless the user approves before that's noticed.
            if let Some(withdrawn) = withdraw_if_stale(state, &row).await? {
                return Err(DecideError::Stale(withdrawn.reason.unwrap_or_default()));
            }
            (
                ProposalStatus::Approved,
                Some(
                    kind.edit(&row.payload, &edits)
                        .map_err(|e| DecideError::Invalid(e.0))?,
                ),
                None,
                Some(&row.payload),
            )
        }
        Verdict::Reject {
            reason,
            comments,
            seen,
        } => {
            if comments.is_empty() {
                (ProposalStatus::Rejected, None, reason, None)
            } else {
                // A merge proposal is the runtime's, with no diff of its own to comment on.
                if !change {
                    return Err(DecideError::Invalid(
                        "only a change, like a pull request or a stack, takes comments on lines; reject this one \
                         with a reason"
                            .into(),
                    ));
                }
                // The comments' lines are those of the version the user read, so the rejection holds to it.
                let Some(seen) = seen else {
                    return Err(DecideError::Invalid(
                        "give `seen`, the `version` whose diff the comments are on".into(),
                    ));
                };
                if seen != db::proposal_version(&row.payload) {
                    return Err(if row.status == ProposalStatus::Pending {
                        DecideError::Moved
                    } else {
                        DecideError::Decided
                    });
                }
                rejected_comments =
                    crate::reviews::check_comments(&comments).map_err(DecideError::Invalid)?;
                (ProposalStatus::Rejected, None, reason, Some(&row.payload))
            }
        }
    };
    let decided = match was {
        // Kept with the rejection, so they're there to read however the notice fares.
        Some(seen) if !rejected_comments.is_empty() => {
            db::reject_with_comments(
                &state.db,
                id,
                seen,
                reason.as_deref(),
                &Value::Array(rejected_comments.clone()),
                decided_by,
            )
            .await?
        }
        _ => {
            db::decide_proposal_as_seen(
                &state.db,
                id,
                was,
                status,
                payload.as_ref(),
                reason.as_deref(),
                decided_by,
            )
            .await?
        }
    };
    let Some(row) = decided else {
        let now = db::get_proposal(&state.db, id).await?;
        return Err(match now {
            Some(now) if now.status == ProposalStatus::Pending => DecideError::Moved,
            _ => DecideError::Decided,
        });
    };
    state.hub.broadcast_proposal(&row.to_api());
    state.events.emit(
        row.session_id,
        events::proposal_decided(
            id,
            &row.kind,
            status == ProposalStatus::Approved,
            decided_by,
            row.decided_at.unwrap_or_else(chrono::Utc::now) - row.created_at,
        ),
    );
    let summary = kind.summary(&row.payload);
    if status == ProposalStatus::Rejected {
        crate::work::follow::proposal_moved(&state.db, id).await;
        state
            .hub
            .notify_own_work(
                row.session_id,
                crate::reviews::rejection_notice(
                    &summary,
                    row.reason.as_deref(),
                    &rejected_comments,
                    change,
                ),
            )
            .await;
        return Ok(Some(row.to_api()));
    }
    // Carrying it out can take a while (GitHub calls), so the approval returns now and the outcome follows as a
    // proposal update.
    let (state, kind) = (state.clone(), kind.clone());
    let mut span = state.traces.linked(
        "sloppod.proposal.carry_out",
        request,
        vec![
            KeyValue::new("sloppod.proposal.id", id.to_string()),
            KeyValue::new("sloppod.proposal.kind", row.kind.clone()),
            KeyValue::new("sloppod.session.id", row.session_id.to_string()),
        ],
    );
    tokio::spawn(async move {
        let outcome = match carry_out(&state, id, kind.as_ref()).await {
            Ok(Some(status)) => {
                if status == ProposalStatus::Failed {
                    span.fail("the proposal failed");
                }
                status.as_str()
            }
            Ok(None) => "not_claimed",
            Err(e) => {
                tracing::error!(proposal = %id, error = %e, "carrying out a proposal");
                span.fail(format!("{e:#}"));
                "error"
            }
        };
        span.set_attribute(KeyValue::new("sloppod.proposal.outcome", outcome));
    });
    Ok(Some(row.to_api()))
}

/// Carries out the approved proposals nobody is carrying out: their runtime restarted, or died, before they were done
/// (ADR 38). Every replica runs this at its start and then every so often; each proposal is carried out by one.
pub async fn resume_approved(state: &AppState) {
    let announcing = state.clone();
    resume(
        &state.db,
        state.replica,
        &state.proposals,
        telling(state),
        move |kind, carried| {
            let state = announcing.clone();
            async move { announce(&state, kind.as_ref(), carried).await }
        },
    )
    .await;
}

/// `resume_approved` without the hub: carries out on `replica` each approved proposal it can take, and gives what each
/// came to to `then`. Answers the tasks it started.
async fn resume<F, Fut>(
    db: &sqlx::PgPool,
    replica: Uuid,
    kinds: &ProposalKinds,
    tell: Tell,
    then: F,
) -> Vec<tokio::task::JoinHandle<()>>
where
    F: Fn(Arc<dyn ProposalKind>, Carried) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let rows = match executions::claimable(db).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "listing approved proposals");
            return Vec::new();
        }
    };
    rows.into_iter()
        .filter_map(|row| {
            let kind = kinds.get(&row.kind)?.clone();
            let (db, then, tell) = (db.clone(), then.clone(), tell.clone());
            Some(tokio::spawn(async move {
                match execute_claimed(&db, replica, row.id, kind.as_ref(), tell).await {
                    Ok(Some(carried)) => then(kind, carried).await,
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!(proposal = %row.id, error = %e, "carrying out a resumed proposal");
                    }
                }
            }))
        })
        .collect()
}

/// The longest wait between tries to record a proposal's outcome.
const OUTCOME_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// Records a proposal's outcome with `write`, trying again with backoff until it lands. The work it records is done
/// by then, so a failed write (the database briefly away) must neither drop its result nor leave the proposal
/// approved for the next startup to carry out again (#326).
async fn until_recorded<F, Fut, R>(id: Uuid, mut write: F) -> R
where
    F: FnMut() -> Fut,
    Fut: Future<Output = sqlx::Result<R>>,
{
    let mut wait = std::time::Duration::from_secs(1);
    loop {
        match write().await {
            Ok(written) => return written,
            Err(e) => {
                tracing::warn!(proposal = %id, error = %e, "recording a proposal's outcome; trying again");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(OUTCOME_RETRY_MAX);
            }
        }
    }
}

/// Carries a proposal out once with `execute`, then records what it came to (its result, or why it failed) with
/// `record`, trying the write again until it lands. The work is never repeated for a write that failed.
async fn execute_then_record<F, Fut, R>(
    id: Uuid,
    execute: impl Future<Output = Result<Value>>,
    mut record: F,
) -> R
where
    F: FnMut(std::result::Result<Value, String>) -> Fut,
    Fut: Future<Output = sqlx::Result<R>>,
{
    let executed = execute.await.map_err(|e| e.0);
    until_recorded(id, || record(executed.clone())).await
}

/// Whether carrying out a proposal changed its session's grants, like a granted request.
fn changed_grants(proposal: &Proposal) -> bool {
    proposal
        .result
        .as_ref()
        .is_some_and(|result| result["grants_changed"] == true)
}

/// Whether a proposal's outcome wakes its session, if it's parked. Carried out, there's mostly nothing for it to do;
/// failing, there may be (#539). A grant it asked for is what it was waiting on, so it's woken for that too. So is
/// one whose result says to wake it (`wakes`), like a grant it asked for that it holds by then.
fn outcome_wakes(proposal: &Proposal) -> bool {
    proposal.error.is_some()
        || changed_grants(proposal)
        || proposal
            .result
            .as_ref()
            .is_some_and(|result| result["wakes"] == true)
}

/// What carrying out a proposal came to, recorded: the proposal as it ended, and its session.
struct Carried {
    finished: db::ProposalRow,
    session: db::SessionRow,
}

/// Tells a proposal's UIs it changed while it's carried out.
type Tell = Arc<dyn Fn(&Proposal) + Send + Sync>;

fn telling(state: &AppState) -> Tell {
    let hub = state.hub.clone();
    Arc::new(move |proposal| hub.broadcast_proposal(proposal))
}

#[cfg(test)]
fn untold() -> Tell {
    Arc::new(|_| {})
}

/// The proposal this task is carrying out, for [`report_progress`].
struct Progressing {
    db: sqlx::PgPool,
    id: Uuid,
    claim: i64,
    tell: Tell,
}

tokio::task_local! {
    static PROGRESSING: Progressing;
}

/// Says on the card of the proposal being carried out what it waits on, and until when at the latest: for a kind's
/// `execute` that waits. It's gone once the proposal is carried out or fails. Does nothing outside carrying one out.
pub async fn report_progress(note: String, until: Option<chrono::DateTime<chrono::Utc>>) {
    let Ok((db, id, claim, tell)) =
        PROGRESSING.try_with(|p| (p.db.clone(), p.id, p.claim, p.tell.clone()))
    else {
        return;
    };
    let progress = json!(sloppod_protocol::api::ProposalProgress {
        note,
        at: Some(chrono::Utc::now().to_rfc3339()),
        until: until.map(|until| until.to_rfc3339()),
    });
    match executions::progress(&db, id, claim, Some(&progress)).await {
        Ok(Some(row)) => tell(&row.to_api()),
        Ok(None) => {}
        Err(e) => tracing::warn!(proposal = %id, error = %e, "recording a proposal's progress"),
    }
}

/// Carries out approved proposal `id`, then tells whoever needs to hear.
/// Carries out approved proposal `id`; says what it came to, or `None` when it wasn't this replica's to carry out.
async fn carry_out(
    state: &AppState,
    id: Uuid,
    kind: &dyn ProposalKind,
) -> anyhow::Result<Option<ProposalStatus>> {
    let Some(carried) = execute_claimed(&state.db, state.replica, id, kind, telling(state)).await?
    else {
        return Ok(None);
    };
    let status = carried.finished.status;
    announce(state, kind, carried).await;
    Ok(Some(status))
}

/// How many proposals a replica carries out at once. Each holds a pooled connection for its lock while it runs (of the
/// 16 `db::connect` gives) and needs another now and then, so most stay free for everything else, the heartbeat too.
const CARRIED_AT_ONCE: usize = 4;
static CARRYING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(CARRIED_AT_ONCE);

/// Carries out approved proposal `id` on `replica`, once however many replicas try (ADR 38): under its lock and a claim
/// on it, with its outcome recorded only under that claim. After an attempt whose outcome isn't known, the kind
/// reconciles instead of executing. `None` if it wasn't this replica's to carry out, or a newer claim records it.
async fn execute_claimed(
    db: &sqlx::PgPool,
    replica: Uuid,
    id: Uuid,
    kind: &dyn ProposalKind,
    tell: Tell,
) -> anyhow::Result<Option<Carried>> {
    let _slot = CARRYING.acquire().await?;
    // Read before it's claimed: a claim this replica took and then gave up on, its heartbeat still going, would keep
    // the proposal from everyone until it stopped.
    let Some(row) = db::get_proposal(db, id).await? else {
        return Ok(None);
    };
    let session = db::get_session(db, row.session_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session gone"))?;
    let Some(execution) = executions::take(db, id, replica).await? else {
        return Ok(None);
    };
    let (claim, uncertain) = (execution.claim, execution.uncertain);
    let proposal = &execution.proposal;
    if uncertain {
        tracing::info!(proposal = %id, kind = %proposal.kind, claim, "carrying out a proposal after an attempt that was cut off");
    }
    let context = session.context();
    let payload = &proposal.payload;
    let target = kind.target(payload);
    let span = crate::github::acting_span(
        &proposal.session_id.to_string(),
        target
            .as_deref()
            .and_then(|repo| context.repo_credential(repo)),
    );
    let execute = async {
        same_identity(&context, target.as_deref(), payload)
            .and_then(|()| may_propose(&context, kind, target.as_deref()))?;
        if uncertain {
            kind.reconcile(&context, id, payload).instrument(span).await
        } else {
            kind.execute(&context, id, payload).instrument(span).await
        }
    };
    let execute = PROGRESSING.scope(
        Progressing {
            db: db.clone(),
            id,
            claim,
            tell,
        },
        execute,
    );
    let finished = execute_then_record(id, execute, |executed| {
        let db = db.clone();
        async move {
            match executed {
                Ok(result) => {
                    executions::finish(
                        &db,
                        id,
                        claim,
                        ProposalStatus::Executed,
                        Some(&result),
                        None,
                    )
                    .await
                }
                Err(e) => {
                    executions::finish(&db, id, claim, ProposalStatus::Failed, None, Some(&e)).await
                }
            }
        }
    })
    .await;
    execution.release().await;
    if finished.is_none() {
        tracing::warn!(proposal = %id, claim, "a newer claim on the proposal records its outcome");
    }
    Ok(finished.map(|finished| Carried { finished, session }))
}

/// Tells the proposal's session, its UIs and whatever follows it what carrying it out came to.
async fn announce(state: &AppState, kind: &dyn ProposalKind, carried: Carried) {
    let Carried { finished, session } = carried;
    let (id, session_id) = (finished.id, finished.session_id);
    let summary = kind.summary(&finished.payload);
    let proposal = finished.to_api();
    state.hub.broadcast_proposal(&proposal);
    let executed = proposal.status == ProposalStatus::Executed;
    state.events.emit(
        session_id,
        events::proposal_carried_out(id, &proposal.kind, executed),
    );
    if executed && proposal.kind == REPORT {
        let rounds = db::reviews(&state.db, id)
            .await
            .map(|rounds| rounds.len())
            .unwrap_or_default();
        state.events.emit(
            session_id,
            events::sub_session_reported(
                proposal.payload["review"]["verdict"]
                    .as_str()
                    .unwrap_or("none"),
                rounds,
                proposal.payload["head_sha"].is_string(),
                chrono::Utc::now() - session.created_at,
            ),
        );
    }
    crate::work::follow::proposal_moved(&state.db, id).await;
    if proposal.status == ProposalStatus::Executed
        && let Some(result) = &proposal.result
        && let Err(e) = crate::work::follow::executed(
            &state.db,
            &session.owner,
            id,
            session_id,
            &proposal.kind,
            &proposal.payload,
            result,
        )
        .await
    {
        tracing::warn!(proposal = %id, error = ?e, "moving the work items a proposal carries out");
    }
    // What it has to tell other sessions, e.g. a report for a sub-session's parent, which is woken for it if it
    // parked meanwhile. Not held to the tree's limit (ADR 27): the reporting sub-session is done, so its place is
    // about to free up, and a report left unread would leave its work with nobody.
    if let Some(result) = &proposal.result {
        for notice in result["notify"].as_array().into_iter().flatten() {
            if let (Some(to), Some(text)) = (
                notice["session"].as_str().and_then(|s| s.parse().ok()),
                notice["text"].as_str(),
            ) {
                let summary = notice["summary"].as_str().map(str::to_owned);
                state
                    .hub
                    .notify_summarised(to, text.to_owned(), summary)
                    .await;
                if let Ok(Some(recipient)) = db::get_session(&state.db, to).await
                    && let Err(e) = lifecycle::wake_for_news(
                        state,
                        &recipient,
                        "a notice from a proposal it's told of",
                    )
                    .await
                {
                    tracing::warn!(session = %to, error = %e, "waking a session for a notice");
                }
            }
        }
    }
    // A proposal that changed the session's grants, like a granted request: its egress, tools and agent follow them
    // before it hears the outcome.
    // One that changed the hosts the owner lets all their sessions reach: each acting one's egress follows.
    if proposal
        .result
        .as_ref()
        .is_some_and(|result| result["owner_hosts_changed"] == true)
    {
        lifecycle::owner_hosts_changed(state, &session.owner);
    }
    if changed_grants(&proposal) {
        lifecycle::follow_grants(state, session_id).await;
    }
    if let Some(repo) = proposal
        .result
        .as_ref()
        .and_then(|result| result["granted_repo"].as_str())
    {
        lifecycle::repo_granted(state, session_id, repo).await;
    }
    state.hub.broadcast_session(session_id).await;
    // The session heard how its review ended already, and there was nothing else to do.
    if kind.is_review() && proposal.error.is_none() {
        return;
    }
    let outcome = match (&proposal.result, &proposal.error) {
        (Some(result), _) => match (result["message"].as_str(), result["url"].as_str()) {
            (Some(message), _) => format!("approved and done. {message}"),
            (None, Some(url)) => format!("approved and done: {url}"),
            (None, None) => "approved and done.".to_owned(),
        },
        (None, Some(error)) => format!("approved, but carrying it out failed: {error}"),
        (None, None) => "approved.".to_owned(),
    };
    let text = format!("sloppod: your proposal ({summary}) was {outcome}");
    if outcome_wakes(&proposal) {
        state.hub.notify_own_work(session_id, text).await;
    } else {
        state.hub.notify_info(session_id, text).await;
    }
    watch_stack(state, &finished);
    watch_landing(state, &finished);
}

/// How often a pull request that waits on something to merge itself is polled (a stack set to merge, or a pull request
/// onto another branch waiting to be on the default branch) until its repository's deliveries arrive (#204); it's
/// checked at each delivery about it too.
const WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// What a watch of a session's pull requests on `repo` acts with, and the span it acts in: whoever the session acts
/// as there (ADR 29). `None` once the session is gone.
async fn watch_client(
    state: &AppState,
    session_id: Uuid,
    repo: &str,
) -> anyhow::Result<Option<(Arc<GitHubApp>, tracing::Span)>> {
    let Some(session) = db::get_session(&state.db, session_id).await? else {
        return Ok(None);
    };
    anyhow::ensure!(!is_hosted(repo), "{repo} isn't on GitHub");
    let context = session.context();
    let credential = context.repo_credential(repo);
    let app = state
        .credentials
        .github_as(&context.owner, credential)
        .await?;
    let span = crate::github::acting_span(&session_id.to_string(), None);
    span.record("credential", credential.unwrap_or("app"));
    Ok(Some((app, span)))
}

/// Watches a stack that's set to merge itself until it has: if a layer moves from the commit that was proposed,
/// however it got there, its auto-merge goes off and the session hears why. Checking at each delivery about a layer and
/// polling narrow the time a moved layer could merge; they don't rule it out. A pull request set to merge by a
/// `github.pr.merge` whose head isn't a branch of the session's (`watch_head`), so pushes to it don't go through the
/// push guard, is watched as a stack of one, and once it moves it's proposed to merge again. Other proposals are left
/// alone.
pub fn watch_stack(state: &AppState, proposal: &db::ProposalRow) {
    let result = proposal.result.clone().unwrap_or_default();
    let single = proposal.kind == MERGE;
    let watched = if single {
        result["watch_head"] == true
    } else {
        proposal.kind == "github.stack.create"
    };
    if !watched || result["auto_merge"] != true {
        return;
    }
    let (pulls, heads): (Vec<Value>, Vec<&Value>) = if single {
        (vec![result.clone()], vec![&proposal.payload])
    } else {
        (
            result["pull_requests"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            stack_layers(&proposal.payload).iter().collect(),
        )
    };
    let layers: Vec<(u64, String)> = pulls
        .iter()
        .zip(heads)
        .filter_map(|(pull, layer)| {
            Some((
                pull["number"].as_u64()?,
                layer["head_sha"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let top_node_id = pulls
        .last()
        .and_then(|pull| pull["node_id"].as_str())
        .unwrap_or_default()
        .to_owned();
    let repo = proposal.payload["repo"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let (state, id, session_id) = (state.clone(), proposal.id, proposal.session_id);
    let mut deliveries = state.github_events.listen();
    let numbers: Vec<u64> = layers.iter().map(|(number, _)| *number).collect();
    const KIND: &str = kinds::STACK_WATCH;
    hold(&state.clone(), KIND, id, move |claim| async move {
        let layers: Vec<(u64, &str)> = layers.iter().map(|(n, sha)| (*n, sha.as_str())).collect();
        let moved = Receipt::claimed(KIND, claim, fingerprint(&[&id.to_string(), "moved"]));
        loop {
            deliveries
                .until(&state.github_events, &repo, &numbers, WATCH_EVERY)
                .await;
            let lock = match turn(&state.db, &LOCKS, KIND, id, claim).await {
                Turn::Go(lock) => lock,
                Turn::Skip => continue,
                Turn::Stop => return,
            };
            let done = 'step: {
                let watching = Watching {
                    db: &state.db,
                    kind: KIND,
                    id,
                    claim,
                    session_id,
                };
                // A notice a worker kept and didn't get told is told first, before GitHub is looked at again: by then
                // it's changed, and gives nothing to tell (ADR 38).
                let pending = match watching.pending().await {
                    Ok(pending) => pending,
                    Err(e) => {
                        tracing::warn!(proposal = %id, error = %e, "reading what a merge watch kept to tell");
                        break 'step false;
                    }
                };
                if let Some(kept) = Kept::from_value(&pending) {
                    break 'step watching.tell_kept(&state.hub, &moved, kept).await;
                }
                let client = match watch_client(&state, session_id, &repo).await {
                    Ok(client) => client,
                    Err(e) => {
                        tracing::warn!(proposal = %id, error = %e, "checking a stack that's set to merge");
                        break 'step false;
                    }
                };
                let checked = match &client {
                    None => Ok(StackWatch::Done),
                    Some((app, span)) => {
                        app.check_merging_stack(&repo, &layers)
                            .instrument(span.clone())
                            .await
                    }
                };
                let checked = match checked {
                    Ok(checked) => checked,
                    Err(e) => {
                        tracing::warn!(proposal = %id, error = %e, "checking a stack that's set to merge");
                        break 'step false;
                    }
                };
                let number = match stack_step(checked, pending["moved"].as_u64()) {
                    StackStep::Wait => break 'step false,
                    StackStep::Forget => {
                        watching.forget().await;
                        break 'step false;
                    }
                    StackStep::End => {
                        end_watch(&state.db, KIND, id, claim, None).await;
                        break 'step true;
                    }
                    StackStep::Tell(number) => number,
                    StackStep::TurnOff(number) => {
                        // Kept before auto-merge goes off, so whoever has the watch then tells it if this worker can't.
                        if !watching.keep(&json!({"moved": number})).await {
                            break 'step false;
                        }
                        let Some((app, span)) = &client else {
                            break 'step false;
                        };
                        if let Err(e) = app
                            .disable_pull_auto_merge_in(&repo, &top_node_id, !single)
                            .instrument(span.clone())
                            .await
                        {
                            tracing::warn!(proposal = %id, error = %e, "turning a moved stack's auto-merge off");
                            break 'step false;
                        }
                        number
                    }
                };
                let text = if single {
                    match moved_head(&state, session_id, &repo, number).await {
                        Ok(text) => text,
                        Err(e) => format!(
                            "sloppod: {} has new commits since it was approved to merge, so its auto-merge is now \
                             off, and it couldn't be proposed to merge again ({e:#}), so it needs merging by hand. {} \
                             It's at {}.",
                            crate::pulls::pull_ref(&repo, number),
                            crate::pulls::TELL_THE_USER,
                            crate::pulls::pull_url(&repo, number)
                        ),
                    }
                } else {
                    format!(
                        "sloppod: {} in your stack has new commits since it was approved, so the stack's auto-merge \
                         is now off and it needs merging by hand. {} It's at {}.",
                        crate::pulls::pull_ref(&repo, number),
                        crate::pulls::TELL_THE_USER,
                        crate::pulls::pull_url(&repo, number)
                    )
                };
                let kept = Kept {
                    text,
                    info: false,
                    merging: None,
                };
                watching.tell(&state.hub, &moved, kept).await
            };
            drop(lock);
            if done {
                return;
            }
        }
    });
}

/// What a stack's watch does next with what it found on GitHub, given the layer it kept as moved before turning
/// auto-merge off, if it did.
#[derive(Debug, PartialEq)]
enum StackStep {
    /// Looks again later.
    Wait,
    /// Forgets the layer it kept: auto-merge was never turned off, and nothing has moved now.
    Forget,
    /// Ends the watch, with nothing to tell.
    End,
    /// Keeps this layer as moved, turns auto-merge off and tells it.
    TurnOff(u64),
    /// Tells this layer moved: auto-merge is off already, by a worker that kept it and didn't get to tell it.
    Tell(u64),
}

fn stack_step(checked: StackWatch, kept: Option<u64>) -> StackStep {
    match (checked, kept) {
        (StackWatch::Done, Some(number)) => StackStep::Tell(number),
        (StackWatch::Done, None) => StackStep::End,
        (StackWatch::Holding, Some(_)) => StackStep::Forget,
        (StackWatch::Holding, None) => StackStep::Wait,
        (StackWatch::Moved(number), _) => StackStep::TurnOff(number),
    }
}

/// The merge watches running on this replica (ADR 38, class 2).
static WATCHES: std::sync::LazyLock<Arc<claims::Watches>> =
    std::sync::LazyLock::new(Default::default);

/// Runs a merge watch on proposal `id` under a claim of `kind` it holds for its life, unless it runs here already or
/// another live replica holds it: every replica resumes the merge watches now and then, and a watch runs once in all.
fn hold<F, Fut>(state: &AppState, kind: &'static str, id: Uuid, watch: F)
where
    F: FnOnce(i64) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let state = state.clone();
    tokio::spawn(async move {
        WATCHES
            .start(&state.db, state.replica, kind, id, watch)
            .await;
    });
}

/// What a merge watch does at its next check.
enum Turn {
    /// Checks, and acts on GitHub, under the watch's lock, as a step a stopping replica lets finish.
    Go((Held, claims::Step)),
    /// Waits for the next check: the database couldn't say.
    Skip,
    /// Stops: another replica took the watch over, or it's no longer to be watched (another worker ended it).
    Stop,
}

/// Takes a merge watch's lock for a check, under which it acts on GitHub (ADR 38: effects outside sloppod run under a
/// lock that a pause can't lose), and checks under it that the watch still holds its claim and that its proposal, read
/// again, is still to be watched, rather than as it was listed. The lock's connection is its own, not the pool's, and
/// `locks` bounds how many are open, so however many watches check at once, the pool is left for their queries.
async fn turn(db: &sqlx::PgPool, locks: &Locks, kind: &'static str, id: Uuid, claim: i64) -> Turn {
    let key = id.to_string();
    let checked = async {
        let lock = locks
            .lock(db, &format!("sloppod.watch:{kind}:{key}"))
            .await?;
        if !claims::still_held(db, kind, &key, claim).await? {
            return Ok(None);
        }
        let Some(proposal) = db::get_proposal(db, id).await? else {
            return Ok(None);
        };
        let result = proposal.result.unwrap_or_default();
        let watched = if kind == kinds::LANDING_WATCH {
            result["auto_merge_waits"] == true
        } else {
            result["watch_ended"] != true
        };
        Ok::<_, sqlx::Error>(watched.then_some(lock))
    };
    match checked.await {
        Ok(Some(lock)) => Turn::Go((lock, claims::step())),
        Ok(None) => Turn::Stop,
        Err(e) => {
            tracing::warn!(proposal = %id, error = %e, "checking a merge watch's claim");
            Turn::Skip
        }
    }
}

/// Records that a merge watch ended, under its claim: a stack's watch ([`db::end_stack_watch`]), or, with whether it's
/// set to merge, a pull request's wait to be on the default branch ([`db::stop_waiting_to_merge`]), forgetting what it
/// kept to tell ([`Kept`]), which was told. Says whether it was recorded; not when the watch was taken over meanwhile,
/// whose new holder decides.
async fn end_watch(
    db: &sqlx::PgPool,
    kind: &str,
    id: Uuid,
    claim: i64,
    merging: Option<bool>,
) -> bool {
    let ended = async {
        let mut tx = db.begin().await?;
        if !claims::holds(&mut tx, kind, &id.to_string(), claim).await? {
            return Ok(false);
        }
        match merging {
            None => db::end_stack_watch(&mut *tx, id).await?,
            Some(merging) => db::stop_waiting_to_merge(&mut *tx, id, merging).await?,
        }
        outbox::clear(&mut tx, kind, &id.to_string()).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(true)
    };
    match ended.await {
        Ok(ended) => ended,
        Err(e) => {
            tracing::warn!(proposal = %id, error = %e, "recording that a merge watch ended");
            false
        }
    }
}

/// A merge watch's notice, decided: kept in the watch's outbox (`outbox`) until its session's queue has it, so a worker
/// that dies or fails to queue it leaves it for whoever has the watch next (ADR 38). `info` is news the agent needn't
/// act on; `merging`, what [`end_watch`] records once it's told.
#[derive(Debug)]
struct Kept {
    text: String,
    info: bool,
    merging: Option<bool>,
}

impl Kept {
    fn to_value(&self) -> Value {
        json!({"text": self.text, "info": self.info, "merging": self.merging})
    }

    /// A decided notice as [`Kept::to_value`] keeps it; `None` for what's kept before it's decided.
    fn from_value(pending: &Value) -> Option<Self> {
        Some(Self {
            text: pending["text"].as_str()?.to_owned(),
            info: pending["info"] == true,
            merging: pending["merging"].as_bool(),
        })
    }
}

/// A merge watch as a worker holds it, under its claim: what it keeps, tells and ends.
#[derive(Clone, Copy)]
struct Watching<'a> {
    db: &'a sqlx::PgPool,
    kind: &'static str,
    id: Uuid,
    claim: i64,
    session_id: Uuid,
}

impl Watching<'_> {
    /// What it kept to tell, `Value::Null` if nothing.
    async fn pending(&self) -> sqlx::Result<Value> {
        Ok(outbox::pending(self.db, self.kind, &self.id.to_string())
            .await?
            .map(|(_, pending)| pending)
            .unwrap_or_default())
    }

    /// Keeps `pending` as what it's about to tell, under its claim; says whether it was kept, and nothing is to be done on
    /// GitHub unless it was.
    async fn keep(&self, pending: &Value) -> bool {
        let key = self.id.to_string();
        match outbox::put(
            self.db,
            self.kind,
            &key,
            self.claim,
            self.session_id,
            pending,
        )
        .await
        {
            Ok(kept) => kept,
            Err(e) => {
                tracing::warn!(proposal = %self.id, error = %e, "keeping what a merge watch is to tell");
                false
            }
        }
    }

    /// Forgets what it kept to tell before acting, once that's seen not to have been done.
    async fn forget(&self) {
        if let Err(e) =
            outbox::drop_pending(self.db, self.kind, &self.id.to_string(), self.claim).await
        {
            tracing::warn!(proposal = %self.id, error = %e, "forgetting what a merge watch kept to tell");
        }
    }

    /// Keeps its decided notice, then tells it as [`Watching::tell_kept`] does; says whether the watch is done.
    async fn tell(&self, hub: &Arc<crate::session::Hub>, receipt: &Receipt, kept: Kept) -> bool {
        self.keep(&kept.to_value()).await && self.tell_kept(hub, receipt, kept).await
    }

    /// Tells a notice it kept under `receipt`, and once its session's queue has it ends the watch ([`end_watch`]); says
    /// whether the watch is done. One that couldn't be queued stays kept, to be told at the next check, by whichever
    /// worker has the watch then.
    async fn tell_kept(
        &self,
        hub: &Arc<crate::session::Hub>,
        receipt: &Receipt,
        kept: Kept,
    ) -> bool {
        let queued = if kept.info {
            hub.notify_info_once(self.session_id, kept.text, receipt)
                .await
        } else {
            hub.notify_once(self.session_id, kept.text, receipt).await
        };
        if !queued {
            tracing::warn!(proposal = %self.id, "a merge watch's notice wasn't queued; told at the next check");
            return false;
        }
        end_watch(self.db, self.kind, self.id, self.claim, kept.merging).await;
        true
    }
}

/// Proposes a pull request set to merge by a `github.pr.merge` to merge again at its head now, which moved by a push the
/// push guard didn't see.
async fn moved_head(
    state: &AppState,
    session_id: Uuid,
    repo: &str,
    number: u64,
) -> anyhow::Result<String> {
    let Some((app, span)) = watch_client(state, session_id, repo).await? else {
        anyhow::bail!("its session is gone");
    };
    let pull = app.pull(repo, number).instrument(span).await?;
    let sha = pull["head"]["sha"].as_str().unwrap_or_default();
    merge::reapprove(state, session_id, repo, number, sha, merge::Why::Moved).await
}

/// Watches a pull request that was approved to merge itself but opened onto another branch, until GitHub has moved
/// it onto the default branch, then sets it to merge if its change is still the one reviewed (#531). Set to merge
/// into the other branch, it could merge just after that branch did, before GitHub moved it, and be lost. Other
/// proposals are left alone.
pub fn watch_landing(state: &AppState, proposal: &db::ProposalRow) {
    let result = proposal.result.clone().unwrap_or_default();
    if proposal.kind != "github.pr.create" || result["auto_merge_waits"] != true {
        return;
    }
    let Some(number) = result["number"].as_u64() else {
        return;
    };
    let reviewed = result["fingerprint"].as_str().map(str::to_owned);
    let payload = proposal.payload.clone();
    let repo = payload["repo"].as_str().unwrap_or_default().to_owned();
    let (state, id, session_id) = (state.clone(), proposal.id, proposal.session_id);
    let mut deliveries = state.github_events.listen();
    const KIND: &str = kinds::LANDING_WATCH;
    hold(&state.clone(), KIND, id, move |claim| async move {
        let landed = Receipt::claimed(KIND, claim, fingerprint(&[&id.to_string(), "landed"]));
        loop {
            deliveries
                .until(&state.github_events, &repo, &[number], WATCH_EVERY)
                .await;
            let lock = match turn(&state.db, &LOCKS, KIND, id, claim).await {
                Turn::Go(lock) => lock,
                Turn::Skip => continue,
                Turn::Stop => return,
            };
            let done = 'step: {
                let watching = Watching {
                    db: &state.db,
                    kind: KIND,
                    id,
                    claim,
                    session_id,
                };
                // As the stack's watch does: what a worker kept and didn't get told is told first.
                let pending = match watching.pending().await {
                    Ok(pending) => pending,
                    Err(e) => {
                        tracing::warn!(proposal = %id, error = %e, "reading what a merge watch kept to tell");
                        break 'step false;
                    }
                };
                if let Some(kept) = Kept::from_value(&pending) {
                    break 'step watching.tell_kept(&state.hub, &landed, kept).await;
                }
                let client = match watch_client(&state, session_id, &repo).await {
                    Ok(client) => client,
                    Err(e) => {
                        tracing::warn!(proposal = %id, error = %e, "checking a pull request waiting to merge");
                        break 'step false;
                    }
                };
                let looked = match &client {
                    None => Ok(Look::Settled(Landing::Gone)),
                    Some((app, span)) => pull_request::look(
                        app,
                        &repo,
                        number,
                        &payload,
                        reviewed.as_deref(),
                        &*state.pushes,
                    )
                    .instrument(span.clone())
                    .await
                    .map_err(|e| anyhow::anyhow!(e.0)),
                };
                let landing = match looked {
                    Ok(Look::Settled(landing)) => match settled(landing, setting(&pending)) {
                        LandingStep::Wait => break 'step false,
                        LandingStep::Forget => {
                            watching.forget().await;
                            break 'step false;
                        }
                        LandingStep::Landed(landing) => landing,
                    },
                    Ok(Look::Ready(ready)) => {
                        // Kept before it's set to merge, so whoever has the watch then tells it if this worker can't.
                        if !watching
                            .keep(&json!({"setting": [&ready.note, ready.merged_in]}))
                            .await
                        {
                            break 'step false;
                        }
                        let Some((app, span)) = &client else {
                            break 'step false;
                        };
                        match ready
                            .enable(app, &repo, &*state.pushes)
                            .instrument(span.clone())
                            .await
                        {
                            Landing::Waiting => break 'step false,
                            landing => landing,
                        }
                    }
                    Err(e) => {
                        tracing::warn!(proposal = %id, error = %e, "checking a pull request waiting to merge");
                        break 'step false;
                    }
                };
                match landing_notice(&repo, number, landing) {
                    Some(kept) => watching.tell(&state.hub, &landed, kept).await,
                    None => {
                        end_watch(&state.db, KIND, id, claim, Some(false)).await;
                        true
                    }
                }
            };
            drop(lock);
            if done {
                return;
            }
        }
    });
}

/// What a landing watch does next with a settled look at its pull request.
#[derive(Debug, PartialEq)]
enum LandingStep {
    /// Looks again later.
    Wait,
    /// Forgets what it kept before setting it to merge: that never took, and it's still waiting.
    Forget,
    /// Tells this, if anything ([`landing_notice`]), and ends the watch.
    Landed(Landing),
}

/// What the landing watch kept as it set its pull request to merge, before it did: its note, and whether that took a
/// merge into the session's branch.
fn setting(pending: &Value) -> Option<(String, bool)> {
    Some((
        pending["setting"][0].as_str()?.to_owned(),
        pending["setting"][1].as_bool()?,
    ))
}

/// What a landing watch makes of a settled `landing`, given what it kept as it set the pull request to merge
/// ([`setting`]), if it did: open and set to merge already, that's what it tells, as the worker that set it didn't.
/// Closed or merged, it tells nothing, whatever was kept.
fn settled(landing: Landing, setting: Option<(String, bool)>) -> LandingStep {
    match (landing, setting) {
        (Landing::AutoMerging, Some((note, merged_in))) => {
            LandingStep::Landed(Landing::Merging { note, merged_in })
        }
        (Landing::Waiting, Some(_)) => LandingStep::Forget,
        (Landing::Waiting, None) => LandingStep::Wait,
        (landing, _) => LandingStep::Landed(landing),
    }
}

/// What a landing watch tells of how its pull request landed, and records ([`Kept`]); nothing when it's gone.
fn landing_notice(repo: &str, number: u64, landing: Landing) -> Option<Kept> {
    let pull = crate::pulls::pull_ref(repo, number);
    match landing {
        Landing::Merging { note, merged_in } => Some(Kept {
            text: format!(
                "sloppod: {pull} was waiting to be on the default branch to merge: {note}. It's now set to merge once \
                 its checks pass."
            ),
            // A merge pushed to its branch is something to pull; otherwise it's what was expected.
            info: !merged_in,
            merging: Some(true),
        }),
        Landing::Off { note, why } => Some(Kept {
            text: format!(
                "sloppod: {pull} was waiting to be on the default branch to merge: {note}. But {why}, so it isn't set to \
                 merge and needs merging by hand. {} It's at {}.",
                crate::pulls::TELL_THE_USER,
                crate::pulls::pull_url(repo, number)
            ),
            info: false,
            merging: Some(false),
        }),
        Landing::Waiting | Landing::Gone | Landing::AutoMerging => None,
    }
}

/// Watches the stacks still set to merge themselves, and the pull requests still waiting to, that no live replica
/// watches: after the runtime restarted, or once a replica that watched them died (ADR 38).
pub async fn resume_merge_watches(state: &AppState) {
    match db::merging_stacks(&state.db).await {
        Ok(rows) => rows.iter().for_each(|row| watch_stack(state, row)),
        Err(e) => tracing::error!(error = %e, "listing stacks set to merge"),
    }
    match db::pulls_waiting_to_merge(&state.db).await {
        Ok(rows) => rows.iter().for_each(|row| watch_landing(state, row)),
        Err(e) => tracing::error!(error = %e, "listing pull requests waiting to merge"),
    }
}

pub async fn detail(state: &AppState, id: Uuid, owner: &str) -> anyhow::Result<Option<Value>> {
    let Some(row) = owned_proposal(state, id, owner).await? else {
        return Ok(None);
    };
    let mut proposal = serde_json::to_value(state.proposals.summarized(row.to_api()))?;
    let kind = state
        .proposals
        .get(&row.kind)
        .ok_or_else(|| anyhow::anyhow!("unknown kind"))?;
    let session = db::get_session(&state.db, row.session_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session gone"))?;
    let span = crate::github::acting_span(&row.session_id.to_string(), None);
    match kind
        .detail(&session.context(), &row.payload)
        .instrument(span)
        .await
    {
        Ok(Value::Object(extra)) => {
            for (k, v) in extra {
                proposal[k] = v;
            }
        }
        Ok(_) => {}
        Err(e) => {
            proposal["diff"] = json!("");
            proposal["commits"] = json!([]);
            proposal["detail_error"] = json!(e.0);
        }
    }
    Ok(Some(proposal))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sloppod_contracts::{Grant, ToolSpec};

    fn session(repos: &[&str]) -> SessionContext {
        SessionContext {
            session_id: Uuid::nil().to_string(),
            owner: "dev".into(),
            role: Default::default(),
            grants: repos
                .iter()
                .map(|r| {
                    Grant::new(
                        "repo",
                        json!({"repo": r, "access": "rw", "branch": "sloppod/00000000"}),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn a_proposal_is_carried_out_as_whoever_it_said_it_would_act_as() {
        let app = session(&["a/one"]);
        let mut mine = session(&["a/one"]);
        mine.grants[0].params["credential"] = json!("c1");
        mine.grants[0].params["as"] = json!("dev");
        assert_eq!(mine.repo_acting_as("A/One"), Some("dev"));
        assert_eq!(app.repo_acting_as("a/one"), None);

        let as_app = json!({"repo": "a/one"});
        let as_dev = json!({"repo": "a/one", "as": "dev"});
        assert!(same_identity(&app, Some("a/one"), &as_app).is_ok());
        assert!(same_identity(&mine, Some("a/one"), &as_dev).is_ok());
        let switched = same_identity(&mine, Some("a/one"), &as_app).unwrap_err();
        assert!(
            switched
                .0
                .contains("proposed to act as the GitHub App, but the session now acts as dev"),
            "{}",
            switched.0
        );
        assert!(same_identity(&app, Some("a/one"), &as_dev).is_err());
        assert!(
            same_identity(&mine, None, &json!({})).is_ok(),
            "nothing on a repository"
        );
    }

    #[test]
    fn a_sub_session_proposes_nothing_where_it_only_inherited_the_users_token() {
        let mut child = session(&["a/one", "a/two"]);
        child.grants[0].params["credential"] = json!("c1");
        child.grants[0].params["as"] = json!("dev");
        child.grants[0].params["operations"] = json!(["read", "push"]);
        let refused = may_propose(&child, &OnRepo, Some("A/One")).unwrap_err();
        assert!(
            refused.0.contains("as dev only to read it and push"),
            "{}",
            refused.0
        );
        assert!(may_propose(&child, &OnRepo, Some("a/two")).is_ok());
        assert!(
            may_propose(&child, &OnRepo, Some("x/y")).is_ok(),
            "not a grant of it"
        );
        assert!(may_propose(&child, &OnRepo, None).is_ok());
        // Its report isn't outward, so it goes through: the parent proposes from it.
        struct Inward;
        #[async_trait::async_trait]
        impl ProposalKind for Inward {
            fn manifest(&self) -> sloppod_contracts::Manifest {
                OnRepo.manifest()
            }
            fn kind(&self) -> String {
                "test.inward".into()
            }
            fn summary(&self, _: &Value) -> String {
                String::new()
            }
            fn tool(&self) -> ToolSpec {
                OnRepo.tool()
            }
            fn outward(&self) -> bool {
                false
            }
            async fn prepare(&self, _: &SessionContext, arguments: Value) -> Result<Value> {
                Ok(arguments)
            }
            async fn detail(&self, _: &SessionContext, _: &Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn execute(&self, _: &SessionContext, _: Uuid, _: &Value) -> Result<Value> {
                Ok(json!({}))
            }
        }
        assert!(may_propose(&child, &Inward, Some("a/one")).is_ok());
    }

    /// A kind that proposes on the repository it's given, and logs from inside its preparation as a GitHub client's
    /// audit does.
    struct OnRepo;

    #[async_trait::async_trait]
    impl ProposalKind for OnRepo {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("test")
        }
        fn kind(&self) -> String {
            "test.on_repo".into()
        }
        fn summary(&self, _: &Value) -> String {
            "something on a repository".into()
        }
        fn tool(&self) -> ToolSpec {
            ToolSpec {
                name: "on_repo".into(),
                description: String::new(),
                input_schema: json!({}),
            }
        }
        async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
            let repo = arguments["repo"].as_str().unwrap_or_default();
            crate::github::record_credential(session.repo_credential(repo));
            tracing::info!("a call made while preparing");
            Ok(json!({"repo": repo}))
        }
        async fn detail(&self, _: &SessionContext, _: &Value) -> Result<Value> {
            Ok(json!({}))
        }
        fn target(&self, payload: &Value) -> Option<String> {
            payload["repo"].as_str().map(str::to_owned)
        }
        async fn execute(&self, _: &SessionContext, _: Uuid, _: &Value) -> Result<Value> {
            Ok(json!({}))
        }
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn every_round_s_payload_says_who_it_acts_as_and_its_calls_are_attributed() {
        let mut mine = session(&["a/one"]);
        mine.session_id = "s-1".into();
        mine.grants[0].params["credential"] = json!("c1");
        mine.grants[0].params["as"] = json!("dev");
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _logging = tracing::subscriber::set_default(subscriber);

        // A first round and a later one (request_review) are prepared the same way.
        for _round in 0..2 {
            let payload = prepared(&OnRepo, &mine, json!({"repo": "a/one"}))
                .await
                .unwrap();
            assert_eq!(payload["as"], "dev");
            assert!(
                same_identity(&mine, Some("a/one"), &payload).is_ok(),
                "it can still be carried out"
            );
        }
        let app = prepared(&OnRepo, &session(&["a/one"]), json!({"repo": "a/one"}))
            .await
            .unwrap();
        assert_eq!(app.get("as"), None);

        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let line = logs
            .lines()
            .find(|l| l.contains("a call made while preparing"))
            .unwrap();
        assert!(
            line.contains("session=s-1") && line.contains("credential=\"c1\""),
            "{line}"
        );
    }

    #[test]
    fn a_reviewed_proposal_whose_change_moved_is_held_for_its_author() {
        use ProposalStatus::*;
        // The same change, as a merge commit or a clean squash leaves it, keeps its review; any other waits for its author.
        assert!(held_for_author(Pending, false, true));
        assert!(!held_for_author(Pending, true, true));
        // Not reviewed before, the user sees it as it is now.
        assert!(!held_for_author(Pending, false, false));
        // Already held: the author's next request_review takes it.
        assert!(!held_for_author(ChangesRequested, false, true));
    }

    #[test]
    fn an_author_hears_its_pushed_proposal_waits_for_its_request_review() {
        let notice = held_notice(Uuid::nil(), "pull request \"Fix\"", "`sloppod/a` moved");
        assert!(notice.contains("held from them"), "{notice}");
        assert!(notice.contains("`request_review` with its id"), "{notice}");
        assert!(notice.contains("Don't withdraw it"), "{notice}");
    }

    #[test]
    fn a_session_hears_its_conflicting_proposal_is_gone_and_what_to_do() {
        let notice = conflict_notice(
            Uuid::nil(),
            "pull request \"Fix\"",
            "main",
            "`sloppod/a` conflicts with `main` in `src/lib.rs`",
        );
        assert!(
            notice.contains("was withdrawn: `sloppod/a` conflicts with `main` in `src/lib.rs`"),
            "{notice}"
        );
        assert!(
            notice.contains("It's gone, and nothing waits on it"),
            "{notice}"
        );
        assert!(
            notice.contains("Merge `main` into your branch") && notice.contains("propose it again"),
            "{notice}"
        );
    }

    #[test]
    fn a_proposal_goes_out_with_its_kind_s_summary() {
        let mut kinds = ProposalKinds::default();
        kinds.register(Arc::new(OnRepo));
        let proposal = |kind: &str| Proposal {
            id: Uuid::nil(),
            session_id: Uuid::nil(),
            kind: kind.into(),
            status: ProposalStatus::Pending,
            payload: json!({}),
            result: None,
            error: None,
            reason: None,
            created_at: String::new(),
            decided_at: None,
            decided_by: None,
            review_session_id: None,
            review_skipped: false,
            summary: None,
            version: None,
            progress: None,
            unreviewed: None,
        };
        assert_eq!(
            kinds
                .summarized(proposal("test.on_repo"))
                .summary
                .as_deref(),
            Some("something on a repository")
        );
        // A kind no longer registered has none, and the UI falls back to the kind's name.
        assert_eq!(kinds.summarized(proposal("test.gone")).summary, None);
    }

    /// A parked session that asked for a grant is woken once it has it; a plain success leaves it parked.
    #[test]
    fn a_granted_request_or_a_failure_wakes_the_session() {
        let outcome = |result: Option<Value>, error: Option<&str>| Proposal {
            id: Uuid::nil(),
            session_id: Uuid::nil(),
            kind: "k".into(),
            status: ProposalStatus::Executed,
            payload: json!({}),
            result,
            error: error.map(str::to_owned),
            reason: None,
            created_at: String::new(),
            decided_at: None,
            decided_by: None,
            review_session_id: None,
            review_skipped: false,
            summary: None,
            version: None,
            progress: None,
            unreviewed: None,
        };
        assert!(outcome_wakes(&outcome(
            Some(json!({"message": "m", "grants_changed": true})),
            None
        )));
        assert!(outcome_wakes(&outcome(None, Some("it failed"))));
        assert!(outcome_wakes(&outcome(
            Some(json!({"message": "m", "grants_changed": false, "wakes": true})),
            None
        )));
        assert!(!outcome_wakes(&outcome(Some(json!({"url": "u"})), None)));
    }

    #[test]
    fn picks_the_target_repository() {
        let one = session(&["a/one"]);
        assert_eq!(target_repo(&one, None).unwrap().repo, "a/one");
        assert_eq!(target_repo(&one, Some("A/One")).unwrap().repo, "a/one");
        assert!(target_repo(&one, Some("a/two")).is_err());
        assert!(target_repo(&session(&[]), None).is_err());
        let two = session(&["a/one", "a/two"]);
        assert!(
            target_repo(&two, None)
                .unwrap_err()
                .0
                .contains("a/one, a/two")
        );
        assert_eq!(target_repo(&two, Some("a/two")).unwrap().repo, "a/two");
    }

    #[test]
    fn picks_the_head_branch() {
        let branch = "sloppod/00000000";
        let s = SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![
                sloppod_contracts::Grant::new(
                    "repo",
                    serde_json::json!({"repo": "a/b", "access": "rw", "branch": branch}),
                ),
                sloppod_contracts::Grant::new(
                    "branch",
                    serde_json::json!({"repo": "a/b", "branch": "renovate/x", "force": false}),
                ),
                sloppod_contracts::Grant::new(
                    "branch",
                    serde_json::json!({"repo": "a/b", "branch": "refs/heads/example", "force": false}),
                ),
                sloppod_contracts::Grant::new(
                    "branch",
                    serde_json::json!({"repo": "a/b", "branch": "example", "force": false}),
                ),
            ],
            role: Default::default(),
        };
        // A branch granted to the session counts as its own; on another repository it doesn't.
        assert_eq!(
            head_branch(&s, "a/b", Some("renovate/x")).unwrap(),
            "renovate/x"
        );
        assert!(head_branch(&s, "a/c", Some("renovate/x")).is_err());
        // A grant of a name under `refs/` stands for nothing: the name means the branch it's a full ref of.
        assert_eq!(
            head_branch(&s, "a/b", Some("refs/heads/example")).unwrap(),
            "example"
        );
        assert_eq!(head_branch(&s, "a/b", Some("example")).unwrap(), "example");
        assert_eq!(head_branch(&s, "a/b", None).unwrap(), branch);
        assert_eq!(head_branch(&s, "a/b", Some(" ")).unwrap(), branch);
        assert_eq!(head_branch(&s, "a/b", Some(branch)).unwrap(), branch);
        assert_eq!(
            head_branch(&s, "a/b", Some("sloppod/00000000-issues")).unwrap(),
            "sloppod/00000000-issues"
        );
        assert_eq!(
            head_branch(&s, "a/b", Some("refs/heads/sloppod/00000000-issues")).unwrap(),
            "sloppod/00000000-issues"
        );
        assert!(head_branch(&s, "a/b", Some("sloppod/00000000-")).is_err());
        assert!(head_branch(&s, "a/b", Some("sloppod/00000000/issues")).is_err());
        assert!(head_branch(&s, "a/b", Some("sloppod/000000001")).is_err());
        assert!(head_branch(&s, "a/b", Some("main")).is_err());
        assert!(head_branch(&s, "a/b", Some("sloppod/00000000-fix+1")).is_err());
        assert!(head_branch(&s, "a/b", Some("sloppod/00000000-a#b")).is_err());
        assert!(head_branch(&s, "a/b", Some("sloppod/00000000-a b")).is_err());
        assert_eq!(
            head_branch(&s, "a/b", Some("sloppod/00000000-v1.2_x")).unwrap(),
            "sloppod/00000000-v1.2_x"
        );
    }

    #[test]
    fn where_the_session_names_its_branches_the_head_is_one_granted() {
        use sloppod_contracts::Grant;
        let repo = Grant::new(
            "repo",
            json!({"repo": "a/b", "access": "rw", "branches": "named"}),
        );
        let feat = Grant::new(
            "branch",
            json!({"repo": "a/b", "branch": "feat/x", "force": false, "exists": false}),
        );
        let theirs = Grant::new(
            "branch",
            json!({"repo": "a/b", "branch": "fix/y", "force": false, "exists": true}),
        );
        let s = |grants: Vec<Grant>| SessionContext {
            session_id: "00000000-0000-0000-0000-000000000000".into(),
            owner: "dev".into(),
            grants,
            role: Default::default(),
        };
        let none = s(vec![repo.clone()]);
        assert!(
            head_branch(&none, "a/b", None)
                .unwrap_err()
                .0
                .contains("request_grant")
        );
        assert!(head_branch(&none, "a/b", Some("sloppod/00000000")).is_err());
        // The branch it asked for as new is its own, so it's the head unless another is named.
        let one = s(vec![repo.clone(), feat.clone(), theirs.clone()]);
        assert_eq!(head_branch(&one, "a/b", None).unwrap(), "feat/x");
        assert_eq!(head_branch(&one, "a/b", Some("fix/y")).unwrap(), "fix/y");
        assert!(head_branch(&one, "a/b", Some("main")).is_err());
        let other = Grant::new(
            "branch",
            json!({"repo": "a/b", "branch": "feat/z", "force": true, "exists": false}),
        );
        let two = s(vec![repo, feat, other]);
        assert!(
            head_branch(&two, "a/b", None)
                .unwrap_err()
                .0
                .contains("`feat/x`, `feat/z`")
        );
    }

    /// An executor that succeeded, then a database that refuses the outcome a few times: the work is done once, and
    /// its result is what's recorded in the end.
    #[tokio::test(start_paused = true)]
    async fn a_failed_outcome_write_is_retried_not_the_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (runs, writes) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let result = json!({"url": "https://github.com/o/r/pull/1"});
        let recorded = execute_then_record(
            Uuid::nil(),
            async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(result.clone())
            },
            |executed| {
                let attempt = writes.fetch_add(1, Ordering::SeqCst);
                async move {
                    match attempt {
                        0..3 => Err(sqlx::Error::PoolTimedOut),
                        _ => Ok(executed),
                    }
                }
            },
        )
        .await;
        assert_eq!(recorded, Ok(result));
        assert_eq!(writes.load(Ordering::SeqCst), 4);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// A fake GitHub whose default branch is `main`, where `behind` lists the branches that are behind `main` with
    /// nothing of their own.
    async fn github_with(behind: &'static [&'static str]) -> GitHubApp {
        use axum::extract::Path;
        use axum::routing::get;
        use axum::{Json, Router};
        let router = Router::new()
            .route(
                "/repos/{owner}/{name}",
                get(|| async { Json(json!({"default_branch": "main"})) }),
            )
            .route(
                "/repos/{owner}/{name}/compare/{*range}",
                get(
                    move |Path((_, _, range)): Path<(String, String, String)>| async move {
                        let (_, head) = range.split_once("...").unwrap();
                        let ahead = u64::from(!behind.contains(&head));
                        Json(json!({"ahead_by": ahead, "commits": []}))
                    },
                ),
            )
            .route(
                "/repos/{owner}/{name}/commits/{*reference}",
                get(|| async { Json(json!({"sha": "f00"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap()
    }

    #[tokio::test]
    async fn a_session_branch_behind_the_default_branch_gives_way_to_it() {
        let app = github_with(&["sloppod/parent", "release"]).await;
        let mut child = session(&["o/r"]);
        child.grants[0].params["branch"] = json!("sloppod/parent-01234567");
        child.grants[0].params["from"] = json!("sloppod/parent");
        let base = |base: &str| current_base(&app, &child, "o/r", base.to_owned());
        // The parent's branch the child started from, behind main: compared from main instead.
        assert_eq!(base("sloppod/parent").await.unwrap(), "main");
        // One with work of its own stays, as does a branch that isn't the session's, behind main or not.
        assert_eq!(
            base("sloppod/parent-01234567").await.unwrap(),
            "sloppod/parent-01234567"
        );
        assert_eq!(base("release").await.unwrap(), "release");
        assert_eq!(base("main").await.unwrap(), "main");
        // The same branch in another repository isn't the session's.
        assert_eq!(
            current_base(&app, &child, "o/other", "sloppod/parent".into())
                .await
                .unwrap(),
            "sloppod/parent"
        );
    }

    #[test]
    fn a_standing_approval_leaves_out_its_paths_and_what_is_in_them() {
        let excluded = vec!["docs/adr/".to_owned(), "Containerfile".to_owned()];
        assert!(leaves_out(&excluded, "docs/adr/0032-graph-autopilot.md"));
        assert!(leaves_out(&excluded, "docs/adr"));
        assert!(leaves_out(&excluded, "Containerfile"));
        assert!(!leaves_out(&excluded, "docs/api.md"));
        assert!(!leaves_out(&excluded, "docs/adrs.md"));
        assert!(!leaves_out(&excluded, "Containerfile.old"));
        let dir = vec!["charts".to_owned()];
        assert!(leaves_out(&dir, "charts/sloppod/values.yaml"));
        assert!(!leaves_out(&dir, "charts.md"));
        assert_eq!(
            clean_excluded_paths(&[" ./docs/adr/ ".into(), "".into(), "docs/adr/".into()]),
            Ok(vec!["docs/adr/".to_owned()])
        );
        assert!(clean_excluded_paths(&["/etc".into()]).is_err());
        assert!(clean_excluded_paths(&["docs/../src".into()]).is_err());
    }

    /// A kind that takes a while over each run, long enough for two replicas carrying it out to overlap, and counts its
    /// runs.
    #[derive(Default)]
    struct Slow {
        executed: std::sync::atomic::AtomicUsize,
        reconciled: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ProposalKind for Slow {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("test")
        }
        fn kind(&self) -> String {
            "test.slow".into()
        }
        fn summary(&self, _: &Value) -> String {
            "something slow".into()
        }
        fn tool(&self) -> ToolSpec {
            OnRepo.tool()
        }
        async fn prepare(&self, _: &SessionContext, arguments: Value) -> Result<Value> {
            Ok(arguments)
        }
        async fn detail(&self, _: &SessionContext, _: &Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn execute(&self, _: &SessionContext, _: Uuid, _: &Value) -> Result<Value> {
            report_progress("taking its time".into(), None).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            self.executed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(json!({"message": "done"}))
        }
        async fn reconcile(&self, _: &SessionContext, _: Uuid, _: &Value) -> Result<Value> {
            self.reconciled
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(Error::new("reconciled"))
        }
    }

    /// An approved proposal of `kind` on a new session of `dev`'s.
    pub(super) async fn approved(db: &sqlx::PgPool, kind: &str, payload: Value) -> Uuid {
        let session = sloppod_db::test_util::session(db, "dev").await;
        let row = db::insert_proposal(db, session, kind, ProposalStatus::Pending, &payload)
            .await
            .unwrap();
        db::decide_proposal(db, row.id, ProposalStatus::Approved, &payload, None, "dev")
            .await
            .unwrap()
            .unwrap();
        row.id
    }

    /// A replica, alive.
    pub(super) async fn replica(db: &sqlx::PgPool) -> Uuid {
        let id = Uuid::now_v7();
        sloppod_db::replicas::register(db, id, None).await.unwrap();
        id
    }

    /// Two replicas starting together, each resuming the approved proposals it finds: one carries the proposal out,
    /// and the other leaves it, whether it finds it locked or finished.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn two_replicas_resuming_together_carry_a_proposal_out_once(db: sqlx::PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let id = approved(&db, "test.slow", json!({})).await;
        let slow = Arc::new(Slow::default());
        let mut kinds = ProposalKinds::default();
        kinds.register(slow.clone());
        let carried = Arc::new(std::sync::Mutex::new(Vec::new()));
        let then = {
            let carried = carried.clone();
            move |_: Arc<dyn ProposalKind>, done: Carried| {
                let carried = carried.clone();
                async move { carried.lock().unwrap().push(done.finished) }
            }
        };
        let (on_a, on_b) = tokio::join!(
            resume(&db, a, &kinds, untold(), then.clone()),
            resume(&db, b, &kinds, untold(), then.clone())
        );
        assert!(!on_a.is_empty() || !on_b.is_empty());
        for task in on_a.into_iter().chain(on_b) {
            task.await.unwrap();
        }
        assert_eq!(slow.executed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(slow.reconciled.load(std::sync::atomic::Ordering::SeqCst), 0);
        let carried = carried.lock().unwrap().clone();
        assert_eq!(carried.len(), 1, "one outcome is announced");
        assert_eq!(carried[0].id, id);
        assert_eq!(carried[0].status, ProposalStatus::Executed);
        // Nothing is left to resume.
        assert!(resume(&db, a, &kinds, untold(), then).await.is_empty());

        // Two taking the same proposal at the same moment: one carries it out, the other finds it locked or done.
        let id = approved(&db, "test.slow", json!({})).await;
        let (on_a, on_b) = tokio::join!(
            execute_claimed(&db, a, id, slow.as_ref(), untold()),
            execute_claimed(&db, b, id, slow.as_ref(), untold())
        );
        assert_eq!(
            [on_a.unwrap().is_some(), on_b.unwrap().is_some()]
                .iter()
                .filter(|carried| **carried)
                .count(),
            1
        );
        assert_eq!(slow.executed.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A proposal whose replica died after claiming it is carried out by another, which reconciles rather than
    /// executing; one whose replica is alive is left to it.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_proposal_its_dead_replica_claimed_is_reconciled(db: sqlx::PgPool) {
        let (dead, alive) = (replica(&db).await, replica(&db).await);
        let id = approved(&db, "test.slow", json!({})).await;
        executions::take(&db, id, dead)
            .await
            .unwrap()
            .unwrap()
            .release()
            .await;
        let slow = Slow::default();
        assert!(
            execute_claimed(&db, alive, id, &slow, untold())
                .await
                .unwrap()
                .is_none(),
            "its replica is alive"
        );
        lapse(&db, dead).await;
        let carried = execute_claimed(&db, alive, id, &slow, untold())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(carried.finished.status, ProposalStatus::Failed);
        assert_eq!(carried.finished.error.as_deref(), Some("reconciled"));
        assert_eq!(slow.executed.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// What a kind says it waits on while it's carried out is recorded and told to its UIs, and gone once it's done.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn progress_while_carrying_out_is_told_and_cleared(db: sqlx::PgPool) {
        let a = replica(&db).await;
        let id = approved(&db, "test.slow", json!({})).await;
        let told = Arc::new(std::sync::Mutex::new(Vec::<Proposal>::new()));
        let telling = told.clone();
        let tell: Tell = Arc::new(move |p| telling.lock().unwrap().push(p.clone()));
        let carried = execute_claimed(&db, a, id, &Slow::default(), tell)
            .await
            .unwrap()
            .unwrap();
        let told = told.lock().unwrap().clone();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].status, ProposalStatus::Approved);
        assert_eq!(
            told[0].progress.as_ref().map(|p| p.note.as_str()),
            Some("taking its time")
        );
        assert!(carried.finished.to_api().progress.is_none());
    }

    /// A database that fails before anything is done leaves the proposal for the next sweep, while the replica that
    /// tried is still alive, and that sweep carries it out as a first attempt.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_failure_before_carrying_out_leaves_the_proposal_to_try_again(db: sqlx::PgPool) {
        let a = replica(&db).await;
        let id = approved(&db, "test.slow", json!({})).await;
        let slow = Slow::default();
        sqlx::query("alter table sessions rename to sessions_away")
            .execute(&db)
            .await
            .unwrap();
        assert!(execute_claimed(&db, a, id, &slow, untold()).await.is_err());
        sqlx::query("alter table sessions_away rename to sessions")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(executions::claimable(&db).await.unwrap().len(), 1);
        let carried = execute_claimed(&db, a, id, &slow, untold())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(carried.finished.status, ProposalStatus::Executed);
        assert_eq!(slow.reconciled.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// More approved proposals than the pool has connections: each holds one for its lock while it runs and needs
    /// another to record what it did, so only a few run at once, and all are carried out.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_backlog_larger_than_the_pool_is_carried_out(db: sqlx::PgPool) {
        let small = sqlx::postgres::PgPoolOptions::new()
            .max_connections(CARRIED_AT_ONCE as u32 + 2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(db.connect_options().as_ref().clone())
            .await
            .unwrap();
        let a = replica(&small).await;
        for _ in 0..12 {
            approved(&small, "test.slow", json!({})).await;
        }
        let slow = Arc::new(Slow::default());
        let mut kinds = ProposalKinds::default();
        kinds.register(slow.clone());
        let tasks = resume(&small, a, &kinds, untold(), |_, _| async {}).await;
        assert_eq!(tasks.len(), 12);
        // Without a bound, every connection holds a lock and waits for another to record its outcome: it hangs.
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            for task in tasks {
                task.await.unwrap();
            }
        })
        .await
        .expect("carried out without running out of connections");
        assert_eq!(slow.executed.load(std::sync::atomic::Ordering::SeqCst), 12);
        assert!(executions::claimable(&small).await.unwrap().is_empty());
    }

    /// More merge watches checking at once than the pool has connections: their locks are held outside it, so each can
    /// still check its claim and proposal, and all of them get to check.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn more_watches_checking_than_the_pool_has_connections_all_check(db: sqlx::PgPool) {
        let small = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(db.connect_options().as_ref().clone())
            .await
            .unwrap();
        let a = replica(&small).await;
        let kind = kinds::LANDING_WATCH;
        let mut watches = Vec::new();
        for _ in 0..3 * sloppod_base::locks::CONNECTIONS {
            let id = approved(&small, "github.pr.create", json!({})).await;
            let waits = json!({"auto_merge_waits": true});
            db::finish_proposal(&small, id, ProposalStatus::Executed, Some(&waits), None)
                .await
                .unwrap();
            let key = id.to_string();
            let claim = claims::take(&small, kind, std::slice::from_ref(&key), a)
                .await
                .unwrap()[&key];
            watches.push((id, claim));
        }
        let locks = Locks::default();
        let checked = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            futures::future::join_all(watches.iter().map(|(id, claim)| {
                let (small, locks) = (&small, &locks);
                async move {
                    let turn = turn(small, locks, kind, *id, *claim).await;
                    // Held a while, as a check of GitHub would.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    matches!(turn, Turn::Go(_))
                }
            })),
        )
        .await
        .expect("every watch gets to check");
        assert!(checked.iter().all(|go| *go), "{checked:?}");

        // One whose wait another worker ended stops.
        let (id, claim) = watches[0];
        db::stop_waiting_to_merge(&small, id, true).await.unwrap();
        assert!(matches!(
            turn(&small, &locks, kind, id, claim).await,
            Turn::Stop
        ));
    }

    /// A worker that changed GitHub and didn't get to tell it, having died or paused, leaves what it kept to whoever
    /// takes the watch over, which finds GitHub changed already and tells that, not nothing (ADR 38). What it kept
    /// before acting is forgotten once that's seen not to have taken.
    #[test]
    fn a_watch_taken_over_after_its_github_change_tells_what_was_kept() {
        use crate::github::StackWatch;
        assert_eq!(stack_step(StackWatch::Done, Some(2)), StackStep::Tell(2));
        assert_eq!(stack_step(StackWatch::Done, None), StackStep::End);
        assert_eq!(
            stack_step(StackWatch::Moved(1), None),
            StackStep::TurnOff(1)
        );
        assert_eq!(
            stack_step(StackWatch::Moved(1), Some(2)),
            StackStep::TurnOff(1)
        );
        assert_eq!(stack_step(StackWatch::Holding, Some(2)), StackStep::Forget);
        assert_eq!(stack_step(StackWatch::Holding, None), StackStep::Wait);

        let pending = json!({"setting": ["it's now onto `main`", true]});
        let kept = setting(&pending);
        assert_eq!(kept, Some(("it's now onto `main`".to_owned(), true)));
        let LandingStep::Landed(landed) = settled(Landing::AutoMerging, kept.clone()) else {
            panic!("set to merge already, it's told");
        };
        let notice = landing_notice("o/r", 8, landed).unwrap();
        assert!(notice.text.contains("now set to merge"), "{}", notice.text);
        assert!(!notice.info, "a merge into its branch is something to pull");
        assert_eq!(notice.merging, Some(true));
        assert_eq!(
            settled(Landing::AutoMerging, None),
            LandingStep::Landed(Landing::AutoMerging)
        );
        // Closed after a worker kept that it would set it to merge, and before it did: that isn't told as set.
        assert_eq!(
            settled(Landing::Gone, kept.clone()),
            LandingStep::Landed(Landing::Gone)
        );
        assert!(landing_notice("o/r", 8, Landing::AutoMerging).is_none());
        assert!(landing_notice("o/r", 8, Landing::Gone).is_none());
        assert_eq!(settled(Landing::Waiting, kept), LandingStep::Forget);
        assert_eq!(settled(Landing::Waiting, None), LandingStep::Wait);
        let off = Landing::Off {
            note: "n".into(),
            why: "w".into(),
        };
        assert!(matches!(
            settled(off, setting(&pending)),
            LandingStep::Landed(Landing::Off { .. })
        ));
    }

    /// A notice whose queueing fails stays kept and the watch goes on, rather than ending with it lost; the replica that
    /// takes the watch over tells it, once, and ends the watch, recording how it ended.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_watch_notice_that_fails_to_queue_is_told_by_whoever_takes_the_watch_over(
        db: sqlx::PgPool,
    ) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let id = approved(&db, "github.pr.create", json!({})).await;
        let waits = json!({"auto_merge_waits": true});
        db::finish_proposal(&db, id, ProposalStatus::Executed, Some(&waits), None)
            .await
            .unwrap();
        let session_id = db::get_proposal(&db, id).await.unwrap().unwrap().session_id;
        let kind = kinds::LANDING_WATCH;
        let key = id.to_string();
        let take = |replica| {
            let (db, key) = (db.clone(), key.clone());
            async move {
                claims::take(&db, kind, std::slice::from_ref(&key), replica)
                    .await
                    .unwrap()[&key]
            }
        };
        let hub = Arc::new(crate::session::Hub::new(Arc::new(
            sloppod_db::store::PgStore(db.clone()),
        )));
        let watching = |claim| Watching {
            db: &db,
            kind,
            id,
            claim,
            session_id,
        };
        let receipt = |claim| Receipt::claimed(kind, claim, fingerprint(&[&key, "landed"]));
        let waiting = || async {
            db::get_proposal(&db, id)
                .await
                .unwrap()
                .unwrap()
                .result
                .unwrap()["auto_merge_waits"]
                == true
        };

        let first = take(a).await;
        let notice = landing_notice(
            "o/r",
            8,
            Landing::Merging {
                note: "it's now onto `main`".into(),
                merged_in: true,
            },
        )
        .unwrap();
        let text = notice.text.clone();
        sqlx::query("alter table notice_receipts rename to notice_receipts_away")
            .execute(&db)
            .await
            .unwrap();
        assert!(
            !watching(first).tell(&hub, &receipt(first), notice).await,
            "not done while its notice isn't queued"
        );
        sqlx::query("alter table notice_receipts_away rename to notice_receipts")
            .execute(&db)
            .await
            .unwrap();
        assert!(waiting().await, "the watch goes on");
        let queued = || async {
            db::queues(&db)
                .await
                .unwrap()
                .into_iter()
                .filter(|(s, _)| *s == session_id)
                .flat_map(|(_, messages)| messages)
                .filter(|m| m["blocks"][0]["text"].as_str() == Some(text.as_str()))
                .count()
        };
        assert_eq!(queued().await, 0);

        // a dies; b takes the watch over and tells what a kept before looking at GitHub again.
        lapse(&db, a).await;
        let second = take(b).await;
        let pending = watching(second).pending().await.unwrap();
        let kept = Kept::from_value(&pending).expect("kept");
        assert_eq!(kept.text, text);
        assert!(
            watching(second)
                .tell_kept(&hub, &receipt(second), kept)
                .await
        );
        assert_eq!(queued().await, 1);
        assert!(!waiting().await, "the watch ended");
        let result = db::get_proposal(&db, id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(result["auto_merge"], true);
        assert_eq!(watching(second).pending().await.unwrap(), Value::Null);

        // a, paused rather than dead, tells its copy late: it's dropped.
        let late = Kept::from_value(&pending).unwrap();
        watching(first).tell_kept(&hub, &receipt(first), late).await;
        assert_eq!(queued().await, 1);
    }

    /// Ages a replica's heartbeat past the point where it counts as dead.
    pub(super) async fn lapse(db: &sqlx::PgPool, replica: Uuid) {
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1",
        )
        .bind(replica)
        .execute(db)
        .await
        .unwrap();
    }

    /// A pull request-like kind whose branch is wherever `tip` says.
    struct OnBranch {
        tip: std::sync::Mutex<&'static str>,
        outward: bool,
    }

    #[async_trait::async_trait]
    impl ProposalKind for OnBranch {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("test")
        }
        fn kind(&self) -> String {
            "test.on_branch".into()
        }
        fn summary(&self, _: &Value) -> String {
            "a branch".into()
        }
        fn tool(&self) -> ToolSpec {
            ToolSpec {
                name: "on_branch".into(),
                description: String::new(),
                input_schema: json!({}),
            }
        }
        fn outward(&self) -> bool {
            self.outward
        }
        fn review_subject(&self, payload: &Value) -> Option<sloppod_contracts::ReviewSubject> {
            Some(sloppod_contracts::ReviewSubject {
                repo: "o/r".into(),
                base: "main".into(),
                head: "sloppod/a".into(),
                head_sha: payload["head_sha"].as_str()?.to_owned(),
                title: payload["title"].as_str()?.to_owned(),
                body: String::new(),
                describes_change: true,
                whole: false,
            })
        }
        async fn prepare(&self, _: &SessionContext, arguments: Value) -> Result<Value> {
            Ok(json!({"title": arguments["title"], "head_sha": *self.tip.lock().unwrap()}))
        }
        async fn prepare_again(
            &self,
            session: &SessionContext,
            payload: Value,
        ) -> Result<Repinned> {
            if *self.tip.lock().unwrap() == "emptied" {
                return Ok(Repinned::Held("`sloppod/a` has nothing left".into()));
            }
            Ok(Repinned::Pinned(self.prepare(session, payload).await?))
        }
        async fn detail(&self, _: &SessionContext, _: &Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn execute(&self, _: &SessionContext, _: Uuid, _: &Value) -> Result<Value> {
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn a_pending_proposal_follows_a_push_to_its_branch_as_a_new_change() {
        let kind = OnBranch {
            tip: std::sync::Mutex::new("aaaaaaaaaa"),
            outward: true,
        };
        let session = session(&[]);
        let proposed = json!({"title": "Fix", "head_sha": "aaaaaaaaaa"});
        assert!(
            pushed_to(&kind, &session, &proposed)
                .await
                .unwrap()
                .is_none(),
            "nothing was pushed"
        );
        *kind.tip.lock().unwrap() = "bbbbbbbbbb";
        let (payload, followed) = pushed_to(&kind, &session, &proposed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, json!({"title": "Fix", "head_sha": "bbbbbbbbbb"}));
        assert_eq!(followed.note, "`sloppod/a` moved from aaaaaaa to bbbbbbb");
        assert!(
            !followed.same_change,
            "a push is a change nobody has reviewed"
        );
        assert!(held_for_author(
            ProposalStatus::Pending,
            followed.same_change,
            true
        ));
        let as_someone = json!({"title": "Fix", "head_sha": "aaaaaaaaaa", "as": "someone"});
        assert!(
            pushed_to(&kind, &session, &as_someone)
                .await
                .unwrap()
                .is_none(),
            "who it acts as was fixed when it was proposed"
        );
        assert!(
            matches!(
                moved_during_round(&kind, &session, &as_someone)
                    .await
                    .unwrap(),
                MovedDuringRound::No
            ),
            "nor is one in review followed, under either identity"
        );
        assert!(matches!(
            moved_during_round(&kind, &session, &proposed).await.unwrap(),
            MovedDuringRound::Moved(note) if note == "`sloppod/a` moved from aaaaaaa to bbbbbbb"
        ));

        let report = OnBranch {
            tip: std::sync::Mutex::new("bbbbbbbbbb"),
            outward: false,
        };
        assert!(
            pushed_to(&report, &session, &proposed)
                .await
                .unwrap()
                .is_none(),
            "what isn't outward is carried out once reviewed, not shown to anyone"
        );
    }

    #[tokio::test]
    async fn a_proposal_that_cannot_be_pinned_again_is_held_on_what_it_was() {
        let kind = OnBranch {
            tip: std::sync::Mutex::new("emptied"),
            outward: true,
        };
        let session = session(&[]);
        let proposed = json!({"title": "Fix", "head_sha": "aaaaaaaaaa"});
        let (payload, followed) = pushed_to(&kind, &session, &proposed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, proposed);
        assert_eq!(
            followed.held.as_deref(),
            Some("`sloppod/a` has nothing left")
        );
        assert!(matches!(
            moved_during_round(&kind, &session, &proposed).await.unwrap(),
            MovedDuringRound::Moved(why) if why == "`sloppod/a` has nothing left"
        ));
    }

    /// A mark approves the description it was proposed for: once the item's description changes, its pending mark is
    /// withdrawn with why, and can't be approved; a mark of another item whose description held stays.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn editing_an_item_withdraws_its_pending_mark(db: sqlx::PgPool) {
        use crate::work::{self, ItemEdit, agent};
        let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
        let grant = agent::grant(&db, "dev", &json!({"graph": graph, "level": "track"}))
            .await
            .unwrap();
        let session = sloppod_db::test_util::session(&db, "dev").await;
        let context = SessionContext {
            session_id: session.to_string(),
            owner: "dev".into(),
            grants: vec![grant],
            role: Default::default(),
        };
        let mut kinds = ProposalKinds::default();
        kinds.register(Arc::new(agent::WorkPlan::new(db.clone())));
        let propose = |title: &'static str| {
            let (db, context) = (db.clone(), context.clone());
            async move {
                let arguments = json!({
                    "action": "add_item", "title": title, "description": "done when X", "unattended": true,
                });
                let added = agent::add_unattended(&db, &context, &arguments)
                    .await
                    .unwrap();
                let row = db::insert_proposal(
                    &db,
                    session,
                    agent::PLAN_KIND,
                    ProposalStatus::Pending,
                    &added.mark,
                )
                .await
                .unwrap();
                (added.item.id, row)
            }
        };
        let (edited, stale) = propose("edited").await;
        let (kept, held) = propose("kept").await;
        assert!(
            withdraw_stale(&db, &kinds, &stale).await.unwrap().is_none(),
            "nothing changed yet"
        );

        let edit = ItemEdit {
            title: None,
            description: Some("which API?".into()),
            unattended: None,
        };
        let actor = work::Actor {
            user: "dev",
            session: Some(session),
        };
        work::edit_item(&db, actor, edited, &edit).await.unwrap();
        let marks =
            db::undecided_proposals_containing(&db, agent::PLAN_KIND, &agent::marking(edited))
                .await
                .unwrap();
        assert_eq!(marks.iter().map(|m| m.id).collect::<Vec<_>>(), [stale.id]);
        let withdrawn = withdraw_stale(&db, &kinds, &marks[0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(withdrawn.status, ProposalStatus::Withdrawn);
        assert!(
            withdrawn
                .reason
                .as_deref()
                .unwrap()
                .contains("description of \"edited\" changed"),
            "{:?}",
            withdrawn.reason
        );
        let notice = stale_notice(
            withdrawn.id,
            "1 change",
            withdrawn.reason.as_deref().unwrap(),
        );
        assert!(notice.contains("propose it again"), "{notice}");
        let approve = |id: Uuid, payload: Value| {
            let db = db.clone();
            async move {
                db::decide_proposal_as_seen(
                    &db,
                    id,
                    Some(&payload),
                    ProposalStatus::Approved,
                    Some(&payload),
                    None,
                    "dev",
                )
                .await
                .unwrap()
            }
        };
        assert!(
            approve(stale.id, stale.payload.clone()).await.is_none(),
            "a withdrawn mark can't be approved"
        );

        // The other item's mark still holds, and is approved and carried out.
        assert!(withdraw_stale(&db, &kinds, &held).await.unwrap().is_none());
        assert!(approve(held.id, held.payload.clone()).await.is_some());
        agent::WorkPlan::new(db.clone())
            .execute(&context, held.id, &held.payload)
            .await
            .unwrap();
        assert!(
            work::item(&db, "dev", kept)
                .await
                .unwrap()
                .unwrap()
                .unattended
        );
    }
}
