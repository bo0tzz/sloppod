//! Setting an open pull request to merge once its required checks pass, at the head commit a person reviewed (ADR 3):
//! one the session didn't open, like a dependency update it looked at, or one of its own whose change moved after it
//! was approved, which the runtime proposes again by itself (`reapprove`). Approving it turns auto-merge on pinned to
//! that commit; a head that moves before then moves the proposal, back through review. Once carried out, the pull
//! request is watched like one sloppod opened, and a later push to it is rechecked (#106).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::{
    Error, Manifest, ProposalKind, RepoGrant, Result, ReviewSubject, SessionContext, ToolSpec,
};
use uuid::Uuid;

use sloppod_contracts::forge::{Forge, PullState, forge_of};
use sloppod_forgejo::Forgejo;

use super::acting::Acting;
use super::{err, target_repo};
use crate::credentials::Credentials;
use crate::github::{AutoMerge, Held, MergeTarget, PushLog, hold_merge};
use crate::{AppState, db};

pub const MERGE: &str = "github.pr.merge";

pub struct Merge {
    credentials: Arc<Credentials>,
    pushes: Arc<dyn PushLog>,
}

impl Merge {
    pub fn new(credentials: Arc<Credentials>, pushes: Arc<dyn PushLog>) -> Self {
        Self {
            credentials,
            pushes,
        }
    }

    async fn app(&self, session: &SessionContext, repo: &str) -> Result<Acting> {
        super::acting_for(&self.credentials, session, repo).await
    }
}

#[async_trait]
impl ProposalKind for Merge {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("github")
    }

    fn kind(&self) -> String {
        MERGE.into()
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "propose_merge".into(),
            description: "Propose setting an open pull request you didn't open (e.g. a dependency update you \
                          reviewed), in a repository this session can push to, to merge once its required checks \
                          pass, at the head commit you reviewed (`sha`). A human reviews its diff; if its head moves \
                          first, the proposal moves with it and is looked at again. On a Forgejo, only pull requests from \
                          this session's own branches."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "Repository as owner/name (host/owner/name off GitHub); needed when the session can push to more than one"},
                    "number": {"type": "integer", "description": "The pull request's number"},
                    "sha": {"type": "string", "description": "The head commit you reviewed"},
                    "review": {"type": "boolean", "description": "Have another model review it before a human sees it; its findings come back to you", "default": false},
                },
                "required": ["number", "sha"],
            }),
        }
    }

    fn target(&self, payload: &Value) -> Option<String> {
        payload["repo"].as_str().map(str::to_owned)
    }

    fn review_subject(&self, payload: &Value) -> Option<ReviewSubject> {
        let field = |key: &str| payload[key].as_str().map(str::to_owned);
        Some(ReviewSubject {
            repo: field("repo")?,
            base: field("base")?,
            head: field("head")?,
            head_sha: field("head_sha")?,
            title: field("title")?,
            body: field("body").unwrap_or_default(),
            describes_change: true,
            whole: false,
        })
    }

    fn summary(&self, payload: &Value) -> String {
        format!(
            "setting #{} on {} to merge",
            payload["number"],
            payload["repo"].as_str().unwrap_or_default()
        )
    }

    /// Only a person approves auto-merge of a commit (ADR 3).
    fn standing_approvable(&self) -> bool {
        false
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let RepoGrant { repo, .. } = target_repo(session, arguments["repo"].as_str())?;
        let app = self.app(session, repo).await?;
        let payload = prepare(&app, repo, &arguments).await?;
        held_by_sloppod(&app, session, repo, &payload)?;
        Ok(payload)
    }

    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let app = self.app(session, repo).await?;
        detail(&app, payload).await
    }

    async fn touched_paths(
        &self,
        session: &SessionContext,
        payload: &Value,
    ) -> Result<Option<Vec<String>>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let app = self.app(session, repo).await?;
        let (Some(base), Some(head_sha)) = (payload["base"].as_str(), payload["head_sha"].as_str())
        else {
            return Err(Error::new("the proposal doesn't say what it changes"));
        };
        let diff = app.diff_to(repo, base, head_sha).await.map_err(err)?;
        crate::rebases::paths(&diff)
            .map(Some)
            .ok_or_else(|| Error::new("a file name in the diff couldn't be read"))
    }

    /// Best effort, and bounded: it's asked under the proposal's row lock, and at approval, which a GitHub that's slow
    /// or failing mustn't hold up; carrying it out refuses a pull request that isn't open anyway.
    async fn stale(&self, session: &SessionContext, payload: &Value) -> Result<Option<String>> {
        if !super::acts_as_proposed(self, session, payload) {
            return Ok(None);
        }
        let repo = payload["repo"].as_str().unwrap_or_default();
        let read = async {
            let app = self.app(session, repo).await?;
            moot(&app, payload).await
        };
        match tokio::time::timeout(STALE_READ, read).await {
            Ok(Ok(why)) => Ok(why),
            Ok(Err(e)) => {
                tracing::debug!(repo, number = %payload["number"], error = %e.0, "reading whether a pull request is still open");
                Ok(None)
            }
            Err(_) => Ok(None),
        }
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let RepoGrant { repo, .. } = target_repo(session, Some(repo))?;
        let app = self.app(session, repo).await?;
        held_by_sloppod(&app, session, repo, payload)?;
        let mut result = set_to_merge(&app, &*self.pushes, payload, SETTLING).await?;
        let head = payload["head"].as_str().unwrap_or_default();
        result["watch_head"] = json!(result["merged"] != true && watches_head(session, repo, head));
        Ok(result)
    }
}

/// How long carrying one out waits for a push to its head that may still be landing, and how often it looks.
#[derive(Clone, Copy)]
pub struct Settling {
    pub every: Duration,
    pub for_at_most: Duration,
}

const SETTLING: Settling = Settling {
    every: Duration::from_secs(30),
    for_at_most: Duration::from_secs(15 * 60),
};

/// Refuses to set a pull request on a Forgejo to merge unless only sloppod's push guard pushes to its head (the
/// session's own branches, [`crate::github::names::is_guarded_branch`]). A Forgejo merges whatever the head is when the
/// checks pass, not the commit that was reviewed (ADR 40), and the guard calls a merge off before each push it lets
/// through; a push it doesn't see, such as a bot's to its own branch, would be merged unreviewed.
fn held_by_sloppod(
    app: &Acting,
    session: &SessionContext,
    repo: &str,
    payload: &Value,
) -> Result<()> {
    let head = payload["head"].as_str().unwrap_or_default();
    if app.is_github() || !watches_head(session, repo, head) {
        return Ok(());
    }
    Err(Error::new(format!(
        "#{}'s branch `{head}` is pushed to outside sloppod too, and on a Forgejo a merge is scheduled for the pull \
         request, not for the commit that was reviewed, so a push there would merge unreviewed: sloppod sets only \
         pull requests from this session's own branches to merge there. It has to be merged by hand",
        payload["number"]
    )))
}

/// Schedules the merge of a pull request on a Forgejo at the commit that was reviewed, held back by pushes as
/// [`hold_merge`] holds GitHub's auto-merge: the push guard logs a push before it calls off the branch's merges, so one
/// scheduled meanwhile is found in the log here, and cancelled.
pub(super) struct ForgejoMerge<'a> {
    pub forgejo: &'a Forgejo,
    pub pushes: &'a dyn PushLog,
    pub repo: &'a str,
    pub number: u64,
    pub head: &'a str,
    pub reviewed: &'a str,
    /// On the push log's clock, from before the head was last read.
    pub since: chrono::DateTime<chrono::Utc>,
}

impl ForgejoMerge<'_> {
    pub async fn hold(&self) -> anyhow::Result<Held> {
        let arm = async {
            self.forgejo
                .schedule_merge(self.repo, self.number, self.reviewed)
                .await?;
            // Scheduled, if not merged: an answer that can't be read is taken for that, and checked as one.
            let merged = matches!(
                self.forgejo.pull(self.repo, self.number).await,
                Ok(pull) if pull.state == PullState::Merged
            );
            Ok(if merged {
                AutoMerge::Merged
            } else {
                AutoMerge::Set
            })
        };
        let disarm = async {
            self.forgejo.cancel_merge(self.repo, self.number).await?;
            Ok(())
        };
        hold_merge(
            self.forgejo,
            self.pushes,
            self.repo,
            &[(self.head, self.reviewed)],
            self.since,
            arm,
            disarm,
        )
        .await
    }

    /// Sets a pull request just opened from `result` onto `base` to merge, as approved with it; `result` comes back
    /// with what was done and a message for the session.
    pub async fn on_opening(&self, base: &str, mut result: Value) -> Value {
        let url = result["url"].as_str().unwrap_or_default().to_owned();
        let onto_default = match Forge::default_branch(self.forgejo, self.repo).await {
            Ok(default) => default == base,
            Err(e) => {
                tracing::warn!(repo = %self.repo, error = %e, "reading the default branch");
                false
            }
        };
        result["auto_merge"] = json!(false);
        if !onto_default {
            result["message"] = json!(format!(
                "{url} is open onto `{base}`, and isn't set to merge: on a Forgejo sloppod sets only a pull request onto \
                 the default branch to merge. Once `{base}` has merged and it's onto the default branch, set it to \
                 merge with `propose_merge`."
            ));
            return result;
        }
        let message = match self.hold().await {
            Ok(Held::Enabled) => {
                result["auto_merge"] = json!(true);
                format!("{url} is open and merges once its required checks pass.")
            }
            Ok(Held::Merged) => {
                result["merged"] = json!(true);
                format!("{url} was opened and merged: its required checks had already passed.")
            }
            Ok(Held::Unsettled(why)) => format!(
                "{url} is open, and isn't set to merge: {why}. Set it to merge with `propose_merge` once its branch \
                 holds still."
            ),
            Err(e) => format!(
                "{url} is open; it couldn't be set to merge ({e:#}), so it needs merging by hand. {}",
                crate::pulls::TELL_THE_USER
            ),
        };
        result["message"] = json!(message);
        result
    }
}

/// Refuses pull request `number`, as GitHub gives it (`pull`), if it can't be set to merge at a head a person approved: it's
/// closed or a draft, its head is in another repository, whose pushes sloppod can't hold back, or it's onto another
/// branch than the default one (#531). Asked when it's proposed and again at each try to set it to merge.
async fn check_mergeable(app: &Acting, repo: &str, number: u64, pull: &Value) -> Result<()> {
    if pull["state"] != "open" {
        return Err(Error::new(format!("#{number} isn't open")));
    }
    if pull["draft"] == true {
        return Err(Error::new(format!(
            "#{number} is a draft, which {} doesn't merge; propose marking it ready with \
             propose_pull_request_updates first",
            forge_of(repo)
        )));
    }
    let from = pull["head"]["repo"]["full_name"]
        .as_str()
        .unwrap_or_default();
    if !from.eq_ignore_ascii_case(repo) {
        return Err(Error::new(format!(
            "#{number} is from another repository ({from}), whose pushes sloppod can't hold back; it can only be \
             merged by hand"
        )));
    }
    let base = pull["base"]["ref"].as_str().unwrap_or_default();
    let default = app.forge().default_branch(repo).await?;
    if base != default {
        return Err(Error::new(format!(
            "#{number} is onto `{base}`, not `{default}`; only a pull request onto the default branch is set to merge"
        )));
    }
    Ok(())
}

const STALE_READ: Duration = Duration::from_secs(10);

/// Why setting the pull request to merge is moot: it merged or was closed meanwhile. Without this, one sent back to a
/// session that never answers stays in review for good.
async fn moot(app: &Acting, payload: &Value) -> Result<Option<String>> {
    let (Some(repo), Some(number)) = (payload["repo"].as_str(), payload["number"].as_u64()) else {
        return Ok(None);
    };
    let pull = app.pull(repo, number).await.map_err(err)?;
    Ok(if pull["state"] == "open" {
        None
    } else if pull["merged_at"].is_string() || pull["merged"] == true {
        Some(format!("#{number} has merged"))
    } else {
        Some(format!("#{number} was closed"))
    })
}

/// The payload for pull request `arguments.number` on `repo` at its head now. From the agent, `sha` is the head it
/// reviewed, which has to be the head now. Prepared again from its own payload (it moved, `head_sha`), it takes the
/// head as it is, keeping the title and body it showed while the head hasn't moved, and `reviewed_sha`, the head last
/// approved, which the change is shown against.
pub async fn prepare(app: &Acting, repo: &str, arguments: &Value) -> Result<Value> {
    let Some(number) = arguments["number"].as_u64() else {
        return Err(Error::new("say which pull request with `number`"));
    };
    let pull = app.pull(repo, number).await.map_err(err)?;
    check_mergeable(app, repo, number, &pull).await?;
    let base = pull["base"]["ref"].as_str().unwrap_or_default();
    let head_sha = pull["head"]["sha"].as_str().unwrap_or_default();
    let again = arguments["head_sha"].as_str();
    match (arguments["sha"].as_str(), again) {
        (Some(sha), _) if sha.len() < 7 || !head_sha.starts_with(sha) => {
            return Err(Error::new(format!(
                "#{number}'s head is {head_sha:.7}, not {sha:.7}: it moved since you looked; review the new commits \
                 and propose it with their sha"
            )));
        }
        (None, None) => {
            return Err(Error::new("say which head commit you reviewed with `sha`"));
        }
        _ => {}
    }
    let unmoved = again == Some(head_sha);
    let kept = |key: &str, now: &Value| {
        if unmoved && arguments[key].is_string() {
            arguments[key].clone()
        } else {
            json!(now.as_str().unwrap_or_default())
        }
    };
    let mut payload = json!({
        "repo": repo,
        "number": number,
        "url": pull["html_url"],
        "author": pull["user"]["login"],
        "title": kept("title", &pull["title"]),
        "body": kept("body", &pull["body"]),
        "base": base,
        "head": pull["head"]["ref"],
        "head_sha": head_sha,
    });
    if let Some(reviewed) = arguments["reviewed_sha"].as_str() {
        payload["reviewed_sha"] = json!(reviewed);
    }
    Ok(payload)
}

/// The change at the proposed head, and, for one approved before at `reviewed_sha`, what changed in it since: the
/// interdiff, file by file.
async fn detail(app: &Acting, payload: &Value) -> Result<Value> {
    let mut detail = super::branch_detail(app.forge(), payload).await?;
    let (Some(reviewed), Some(diff)) = (payload["reviewed_sha"].as_str(), detail["diff"].as_str())
    else {
        return Ok(detail);
    };
    let repo = payload["repo"].as_str().unwrap_or_default();
    let base = payload["base"].as_str().unwrap_or_default();
    match app.diff_to(repo, base, reviewed).await {
        Ok(before) => detail["interdiff"] = json!(interdiff(&before, diff)),
        // A commit force-pushed away can be gone; the whole change is still there to review.
        Err(e) => detail["interdiff_error"] = json!(e.to_string()),
    }
    Ok(detail)
}

/// The diff's sections, one per file, by its `diff --git` header, without what a rebase alone changes: blob ids and
/// where hunks start. A binary file's section keeps its blob ids, the only part of it that says what changed.
fn by_file(diff: &str) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = Vec::new();
    let mut index = String::new();
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            files.push((line.to_owned(), String::new()));
            index.clear();
            continue;
        }
        let Some((_, text)) = files.last_mut() else {
            continue;
        };
        if line.starts_with("index ") {
            index = line.to_owned();
            continue;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            text.push_str(&index);
            text.push('\n');
        }
        if line.starts_with("@@") {
            text.push_str("@@\n");
            continue;
        }
        text.push_str(line);
        text.push('\n');
    }
    files
}

/// How the change `after` differs from the change `before`, as a unified diff of each file's part of them: the lines
/// of a file's diff that were added or dropped. Empty when the change is the same.
pub fn interdiff(before: &str, after: &str) -> String {
    let (before, after) = (by_file(before), by_file(after));
    let mut headers: Vec<&String> = after.iter().map(|(header, _)| header).collect();
    for (header, _) in &before {
        if !headers.contains(&header) {
            headers.push(header);
        }
    }
    let find = |files: &[(String, String)], header: &str| {
        files
            .iter()
            .find(|(h, _)| h == header)
            .map(|(_, text)| text.clone())
    };
    let mut out = String::new();
    for header in headers {
        let (was, now) = (find(&before, header), find(&after, header));
        if was == now {
            continue;
        }
        let path = header
            .strip_prefix("diff --git a/")
            .and_then(|names| names.split(" b/").next())
            .unwrap_or(header);
        out.push_str(&format!("diff --git a/{path} b/{path}\n"));
        let side = |side: &str, there: bool| {
            if there {
                format!("{side}/{path}")
            } else {
                "/dev/null".to_owned()
            }
        };
        out.push_str(
            &diffy::DiffOptions::new()
                .set_original_filename(side("a", was.is_some()))
                .set_modified_filename(side("b", now.is_some()))
                .create_patch(
                    was.as_deref().unwrap_or_default(),
                    now.as_deref().unwrap_or_default(),
                )
                .to_string(),
        );
    }
    out
}

/// Sets the pull request to merge at the proposed head, if that's still its head, once no push to it may still be
/// landing (`GitHubApp::enable_auto_merge_held`): one let through lately is waited out, for at most `settling`.
/// Records the change's fingerprint, which a later push is compared with (#106).
pub async fn set_to_merge(
    app: &Acting,
    pushes: &dyn PushLog,
    payload: &Value,
    settling: Settling,
) -> Result<Value> {
    let repo = payload["repo"].as_str().unwrap_or_default();
    let number = payload["number"].as_u64().unwrap_or_default();
    let head = payload["head"].as_str().unwrap_or_default();
    let approved = payload["head_sha"].as_str().unwrap_or_default();
    let base = payload["base"].as_str().unwrap_or_default();
    let deadline = tokio::time::Instant::now() + settling.for_at_most;
    let gives_up =
        chrono::Utc::now() + chrono::Duration::from_std(settling.for_at_most).unwrap_or_default();
    let mut waiting_on = None;
    loop {
        let since = pushes.mark().await.map_err(err)?;
        let pull = app.pull(repo, number).await.map_err(err)?;
        check_mergeable(app, repo, number, &pull).await?;
        // Retargeted, or its head now another branch at the same commit: not what was approved.
        for (what, now, proposed) in [
            ("base", &pull["base"]["ref"], base),
            ("head branch", &pull["head"]["ref"], head),
        ] {
            if now.as_str() != Some(proposed) {
                return Err(Error::new(format!(
                    "#{number}'s {what} is now `{}`, not `{proposed}` as it was proposed, so it wasn't set to merge",
                    now.as_str().unwrap_or_default()
                )));
            }
        }
        let current = pull["head"]["sha"].as_str().unwrap_or_default();
        if current != approved {
            return Err(Error::new(format!(
                "#{number}'s head moved since it was proposed (from {approved:.7} to {current:.7}), so it wasn't set \
                 to merge; the new commits need reviewing"
            )));
        }
        let mut result = json!({
            "number": number,
            "url": pull["html_url"],
        });
        let held = match app {
            Acting::GitHub(app) => {
                result["node_id"] = pull["node_id"].clone();
                // Nothing rechecks a push to a Forgejo's pull request, which this is for (#106).
                match app.diff_to(repo, base, approved).await {
                    Ok(diff) => {
                        if let Some(fingerprint) = crate::rebases::fingerprint(&diff) {
                            result["fingerprint"] = json!(fingerprint);
                        }
                    }
                    Err(e) => tracing::warn!(%repo, error = %e, "fingerprinting a pull request"),
                }
                app.enable_auto_merge_held(
                    repo,
                    pull["node_id"].as_str().unwrap_or_default(),
                    &[(head, approved)],
                    approved,
                    pushes,
                    since,
                    MergeTarget::Pull {
                        merge_if_clean: true,
                    },
                )
                .await
            }
            Acting::Forgejo(forgejo) => {
                let merging = ForgejoMerge {
                    forgejo,
                    pushes,
                    repo,
                    number,
                    head,
                    reviewed: approved,
                    since,
                };
                merging.hold().await
            }
        }
        .map_err(err)?;
        match held {
            // Merged at `approved` already: its base was read just before, and a merged pull request can't be
            // retargeted.
            Held::Merged => {
                result["merged"] = json!(true);
                result["message"] = json!(format!(
                    "{} merged: its required checks had already passed.",
                    pull["html_url"].as_str().unwrap_or_default()
                ));
                return Ok(result);
            }
            Held::Enabled => {
                // GitHub pins the head it merges, not the base: one retargeted meanwhile, or whose base can't be read
                // again, has it turned off again.
                let doubt = match app.pull(repo, number).await {
                    Ok(after) if after["base"]["ref"].as_str() == Some(base) => None,
                    Ok(_) => Some("it was retargeted while it was being set to merge".to_owned()),
                    Err(e) => Some(format!(
                        "its base couldn't be read again once it was set to merge ({e:#})"
                    )),
                };
                if let Some(doubt) = doubt {
                    let disarmed = match app {
                        Acting::GitHub(app) => {
                            let node_id = pull["node_id"].as_str().unwrap_or_default();
                            app.disable_pull_auto_merge_in(repo, node_id, false).await
                        }
                        Acting::Forgejo(forgejo) => forgejo
                            .cancel_merge(repo, number)
                            .await
                            .map(|_| ())
                            .map_err(anyhow::Error::from),
                    };
                    if let Err(e) = disarmed {
                        return Err(Error::new(format!(
                            "#{number}: {doubt}, and auto-merge couldn't be turned off again ({e:#}), so it may still \
                             be on: turn it off by hand at {}",
                            pull["html_url"].as_str().unwrap_or_default()
                        )));
                    }
                    return Err(Error::new(format!(
                        "#{number}: {doubt}, so auto-merge was turned off again"
                    )));
                }
                result["auto_merge"] = json!(true);
                result["message"] = json!(format!(
                    "{} merges once its required checks pass.",
                    pull["html_url"].as_str().unwrap_or_default()
                ));
                return Ok(result);
            }
            Held::Unsettled(why) if tokio::time::Instant::now() >= deadline => {
                return Err(Error::new(format!("it wasn't set to merge: {why}")));
            }
            Held::Unsettled(why) => {
                if waiting_on.as_ref() != Some(&why) {
                    super::report_progress(
                        format!(
                            "Waiting to set it to merge: {why}. Looking again every {}s.",
                            settling.every.as_secs().max(1)
                        ),
                        Some(gives_up),
                    )
                    .await;
                    waiting_on = Some(why);
                }
                tokio::time::sleep(settling.every).await
            }
        }
    }
}

/// What moved a pull request set to merge from the change approved.
#[derive(Clone, Copy)]
pub enum Why {
    /// The session pushed to it, and the change isn't the one approved (#106).
    Pushed,
    /// Its head moved by a push the push guard didn't see, as a bot's to its own branch.
    Moved,
}

/// Has a person approve again a pull request set to merge whose change moved: it's proposed to merge at its head now,
/// `sha` or wherever it moved since, shown against the change last approved. One already waiting is left to follow its
/// head. Returns what to tell the session.
pub async fn reapprove(
    state: &AppState,
    session_id: Uuid,
    repo: &str,
    number: u64,
    sha: &str,
    why: Why,
) -> anyhow::Result<String> {
    let pull = crate::pulls::pull_ref(repo, number);
    let what = match why {
        Why::Pushed => format!(
            "after your push, the change {pull} makes isn't the one that was approved, so auto-merge is off"
        ),
        Why::Moved => format!(
            "{pull} has new commits since it was approved to merge, so its auto-merge is now off"
        ),
    };
    if let Some(waiting) = db::undecided_merge_proposal(&state.db, repo, number).await? {
        return Ok(format!(
            "sloppod: {what}. It's already proposed to merge again ({}), and that proposal moves to its new commits \
             by itself, for the user to approve; you'll be told how that goes.",
            waiting.id
        ));
    }
    // Prepared as if again, so a push that landed since is taken as it is: the proposal follows its head anyway. Made
    // as the session's own would be, under its review policy and its grant's say on proposing.
    let mut arguments = json!({"repo": repo, "number": number, "head_sha": sha});
    if let Some(reviewed) = db::pull_approved_head(&state.db, repo, number).await? {
        arguments["reviewed_sha"] = json!(reviewed);
    }
    let proposal = super::propose(state, session_id, "propose_merge", arguments, None)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let next = match why {
        Why::Pushed => {
            " Pushing again moves that proposal to your new commits: there's nothing to propose yourself."
        }
        Why::Moved => {
            " If it moves again, that proposal moves with it: there's nothing to propose yourself."
        }
    };
    Ok(format!(
        "sloppod: {what}. sloppod proposed setting it to merge again at {:.7} ({}), showing the user what changed \
         since they approved it; you'll be told how that goes.{next}",
        proposal.payload["head_sha"].as_str().unwrap_or(sha),
        proposal.id
    ))
}

/// What the rechecks of pushes propose a changed pull request to merge again with.
pub struct Reapproving;

#[async_trait]
impl crate::rebases::Reapprove for Reapproving {
    async fn reapprove(
        &self,
        state: &AppState,
        recheck: &crate::rebases::Recheck,
        pull: u64,
    ) -> anyhow::Result<String> {
        reapprove(
            state,
            recheck.session,
            &recheck.repo,
            pull,
            &recheck.sha,
            Why::Pushed,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::routing::{get, post};
    use axum::{Json, Router};

    use super::*;
    use crate::github::LocalPushes;

    const BEFORE: &str = "diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,6 +10,7 @@ fn main() {
     let a = 1;
-    let b = 2;
+    let b = 3;
     done();
 }
";

    #[test]
    fn the_interdiff_shows_what_changed_in_the_change() {
        // Rebased: other blob ids and line numbers, the same change.
        let rebased = BEFORE
            .replace("1111111..2222222", "3333333..4444444")
            .replace("@@ -10,6 +10,7 @@", "@@ -40,6 +40,7 @@");
        assert_eq!(interdiff(BEFORE, &rebased), "");
        // A fix on top, and a new file.
        let fixed = format!(
            "{}diff --git a/b.md b/b.md\nnew file mode 100644\n--- /dev/null\n+++ b/b.md\n@@ -0,0 +1 @@\n+hello\n",
            BEFORE.replace("let b = 3", "let b = 4")
        );
        let shown = interdiff(BEFORE, &fixed);
        assert!(
            shown.contains("diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n"),
            "{shown}"
        );
        assert!(
            shown.contains("\n-+    let b = 3;\n++    let b = 4;\n"),
            "{shown}"
        );
        assert!(
            shown.contains("diff --git a/b.md b/b.md\n--- /dev/null\n+++ b/b.md\n"),
            "{shown}"
        );
        assert!(shown.contains("\n++hello\n"), "{shown}");
        // A file the change no longer touches.
        let dropped = interdiff(&fixed, BEFORE);
        assert!(dropped.contains("--- a/b.md\n+++ /dev/null\n"), "{dropped}");
    }

    #[test]
    fn a_binary_file_that_changed_shows_in_the_interdiff() {
        let binary = |blobs: &str| {
            format!(
                "diff --git a/logo.png b/logo.png\nindex {blobs} 100644\nBinary files a/logo.png and b/logo.png differ\n"
            )
        };
        let shown = interdiff(&binary("1111111..2222222"), &binary("1111111..3333333"));
        assert!(
            shown.contains("-index 1111111..2222222 100644\n+index 1111111..3333333 100644\n"),
            "{shown}"
        );
        assert_eq!(
            interdiff(&binary("1111111..2222222"), &binary("1111111..2222222")),
            ""
        );
    }

    #[tokio::test]
    async fn a_pull_request_retargeted_or_moved_to_another_branch_is_not_set_to_merge() {
        let payload = json!({"repo": "o/r", "number": 12, "head": "renovate/x", "head_sha": "a1", "base": "main"});
        let retargeted = Fake {
            base: "release".into(),
            ..fake(&["a1"])
        };
        let (held, app) = github(retargeted).await;
        assert!(
            set_to_merge(&app, &LocalPushes::default(), &payload, QUICK)
                .await
                .is_err()
        );
        assert!(held.writes.lock().unwrap().is_empty());
        // The same commit, now another branch's head.
        let (fake, app) = github(fake(&["a1"])).await;
        let mut elsewhere = payload.clone();
        elsewhere["head"] = json!("renovate/y");
        let failed = set_to_merge(&app, &LocalPushes::default(), &elsewhere, QUICK)
            .await
            .unwrap_err();
        assert!(
            failed.0.contains("head branch is now `renovate/x`"),
            "{}",
            failed.0
        );
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    /// A fake GitHub with one pull request, #12 from `renovate/x`, whose head is `heads`'s next on each lookup.
    #[derive(Default)]
    struct Fake {
        heads: Mutex<Vec<String>>,
        from: String,
        base: String,
        draft: bool,
        /// `Some(merged)` once it was merged or closed.
        ended: Option<bool>,
        writes: Mutex<Vec<String>>,
        /// GitHub fails to read the pull request once auto-merge is on.
        unreadable_once_enabled: bool,
    }

    type Shared = State<Arc<Fake>>;

    impl Fake {
        fn head(&self) -> String {
            let mut heads = self.heads.lock().unwrap();
            if heads.len() > 1 {
                heads.remove(0)
            } else {
                heads[0].clone()
            }
        }
    }

    async fn repo(State(_): Shared) -> Json<Value> {
        Json(
            json!({"default_branch": "main", "allow_squash_merge": false, "allow_merge_commit": false, "allow_rebase_merge": true}),
        )
    }

    async fn pull(
        State(fake): Shared,
        Path((_, _, number)): Path<(String, String, u64)>,
    ) -> std::result::Result<Json<Value>, axum::http::StatusCode> {
        let enabled = fake
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.starts_with("enable"));
        if fake.unreadable_once_enabled && enabled {
            return Err(axum::http::StatusCode::BAD_GATEWAY);
        }
        Ok(Json(json!({
            "number": number, "draft": fake.draft, "node_id": "PR12",
            "state": if fake.ended.is_some() { "closed" } else { "open" },
            "merged_at": if fake.ended == Some(true) { json!("2026-12-25T00:00:00Z") } else { Value::Null },
            "html_url": "https://github.com/o/r/pull/12", "title": "Update x", "body": "Bumps x.",
            "user": {"login": "renovate[bot]"},
            "head": {"ref": "renovate/x", "sha": fake.head(), "repo": {"full_name": fake.from}},
            "base": {"ref": fake.base},
        })))
    }

    async fn commit(State(fake): Shared) -> Json<Value> {
        Json(json!({"sha": fake.head()}))
    }

    async fn compare(State(_): Shared) -> String {
        BEFORE.to_owned()
    }

    async fn graphql(State(fake): Shared, Json(body): Json<Value>) -> Json<Value> {
        let variables = &body["variables"];
        let id = variables["id"].as_str().unwrap();
        let write = if body["query"]
            .as_str()
            .unwrap()
            .contains("disablePullRequestAutoMerge")
        {
            format!("disable {id}")
        } else {
            format!("enable {id} at {}", variables["head"].as_str().unwrap())
        };
        fake.writes.lock().unwrap().push(write);
        Json(json!({"data": {}}))
    }

    async fn github(fake: Fake) -> (Arc<Fake>, Acting) {
        let fake = Arc::new(fake);
        let router = Router::new()
            .route("/repos/{owner}/{name}", get(repo))
            .route("/repos/{owner}/{name}/pulls/{number}", get(pull))
            .route("/repos/{owner}/{name}/commits/{*sha}", get(commit))
            .route("/repos/{owner}/{name}/compare/{range}", get(compare))
            .route("/graphql", post(graphql))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let app = crate::github::GitHubApp::for_user_with_api(&api, "token".into(), "octo".into())
            .unwrap();
        (fake, Acting::GitHub(Arc::new(app)))
    }

    fn fake(heads: &[&str]) -> Fake {
        Fake {
            heads: Mutex::new(heads.iter().map(|h| (*h).to_owned()).collect()),
            from: "o/r".into(),
            base: "main".into(),
            ..Fake::default()
        }
    }

    const QUICK: Settling = Settling {
        every: Duration::from_millis(1),
        for_at_most: Duration::from_millis(50),
    };

    #[tokio::test]
    async fn a_pull_request_is_proposed_at_the_head_the_session_reviewed() {
        let (_, app) = github(fake(&["abcdef1234"])).await;
        let payload = prepare(&app, "o/r", &json!({"number": 12, "sha": "abcdef1"}))
            .await
            .unwrap();
        assert_eq!(payload["head_sha"], "abcdef1234");
        assert_eq!(payload["head"], "renovate/x");
        assert_eq!(payload["author"], "renovate[bot]");
        assert_eq!(payload["base"], "main");
        // A head that moved since the session looked, or none named.
        for arguments in [
            json!({"number": 12, "sha": "0000000"}),
            json!({"number": 12, "sha": "abc"}),
            json!({"number": 12}),
        ] {
            assert!(
                prepare(&app, "o/r", &arguments).await.is_err(),
                "{arguments}"
            );
        }
    }

    #[tokio::test]
    async fn one_that_merged_or_was_closed_meanwhile_is_moot() {
        let payload = json!({"repo": "o/r", "number": 12});
        for (ended, why) in [
            (None, None),
            (Some(true), Some("#12 has merged")),
            (Some(false), Some("#12 was closed")),
        ] {
            let (_, app) = github(Fake {
                ended,
                ..fake(&["a1"])
            })
            .await;
            assert_eq!(moot(&app, &payload).await.unwrap().as_deref(), why);
        }
    }

    #[tokio::test]
    async fn what_cant_be_held_to_a_reviewed_head_isnt_proposed() {
        for broken in [
            Fake {
                draft: true,
                ..fake(&["a1"])
            },
            Fake {
                from: "someone/fork".into(),
                ..fake(&["a1"])
            },
            Fake {
                base: "release".into(),
                ..fake(&["a1"])
            },
        ] {
            let (_, app) = github(broken).await;
            assert!(
                prepare(&app, "o/r", &json!({"number": 12, "sha": "a1a1a1a"}))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn prepared_again_it_follows_the_head_and_keeps_what_it_shows_against() {
        let (_, app) = github(fake(&["b2b2b2b2"])).await;
        let mut proposed = json!({"repo": "o/r", "number": 12, "head_sha": "a1a1a1a1", "title": "Edited", "reviewed_sha": "0f0f0f0"});
        let moved = prepare(&app, "o/r", &proposed).await.unwrap();
        assert_eq!(moved["head_sha"], "b2b2b2b2");
        assert_eq!(moved["reviewed_sha"], "0f0f0f0");
        assert_eq!(
            moved["title"], "Update x",
            "a moved head shows the pull request as it is now"
        );
        proposed["head_sha"] = json!("b2b2b2b2");
        assert_eq!(
            prepare(&app, "o/r", &proposed).await.unwrap()["title"],
            "Edited"
        );
    }

    #[tokio::test]
    async fn approving_sets_it_to_merge_at_the_approved_head() {
        let (fake, app) = github(fake(&["a1"])).await;
        let payload = json!({"repo": "o/r", "number": 12, "head": "renovate/x", "head_sha": "a1", "base": "main"});
        let result = set_to_merge(&app, &LocalPushes::default(), &payload, QUICK)
            .await
            .unwrap();
        assert_eq!(result["auto_merge"], true);
        assert_eq!(result["number"], 12);
        assert_eq!(
            result["fingerprint"].as_str(),
            crate::rebases::fingerprint(BEFORE).as_deref()
        );
        assert_eq!(*fake.writes.lock().unwrap(), ["enable PR12 at a1"]);
    }

    #[tokio::test]
    async fn auto_merge_that_cant_be_checked_once_on_is_turned_off_again() {
        let (fake, app) = github(Fake {
            unreadable_once_enabled: true,
            ..fake(&["a1"])
        })
        .await;
        let payload = json!({"repo": "o/r", "number": 12, "head": "renovate/x", "head_sha": "a1", "base": "main"});
        let failed = set_to_merge(&app, &LocalPushes::default(), &payload, QUICK)
            .await
            .unwrap_err();
        assert!(failed.0.contains("turned off again"), "{}", failed.0);
        assert_eq!(
            *fake.writes.lock().unwrap(),
            ["enable PR12 at a1", "disable PR12"]
        );
    }
    #[tokio::test]
    async fn a_head_that_moved_is_not_set_to_merge() {
        let (fake, app) = github(fake(&["b2"])).await;
        let payload = json!({"repo": "o/r", "number": 12, "head": "renovate/x", "head_sha": "a1", "base": "main"});
        let failed = set_to_merge(&app, &LocalPushes::default(), &payload, QUICK)
            .await
            .unwrap_err();
        assert!(
            failed.0.contains("moved since it was proposed"),
            "{}",
            failed.0
        );
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_push_that_may_still_be_landing_is_waited_out() {
        let (fake, app) = github(fake(&["a1"])).await;
        let pushes = LocalPushes::default();
        // The push that put the approved commit there has landed; one sent from it since may still land on it.
        pushes.admit("o/r", "renovate/x", "a0").await.unwrap();
        pushes.admit("o/r", "renovate/x", "a1").await.unwrap();
        let payload = json!({"repo": "o/r", "number": 12, "head": "renovate/x", "head_sha": "a1", "base": "main"});
        let failed = set_to_merge(&app, &pushes, &payload, QUICK)
            .await
            .unwrap_err();
        assert!(failed.0.contains("may still be landing"), "{}", failed.0);
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_push_that_landed_the_approved_head_isnt_waited_out() {
        let (fake, app) = github(fake(&["a1"])).await;
        let pushes = LocalPushes::default();
        // Approved just after the push from `a0` to `a1` landed: nothing else can land on `a1` but a push from it.
        pushes.admit("o/r", "renovate/x", "a0").await.unwrap();
        let payload = json!({"repo": "o/r", "number": 12, "head": "renovate/x", "head_sha": "a1", "base": "main"});
        let result = set_to_merge(&app, &pushes, &payload, QUICK).await.unwrap();
        assert_eq!(result["auto_merge"], true);
        assert_eq!(*fake.writes.lock().unwrap(), ["enable PR12 at a1"]);
    }
}

/// Whether a pull request set to merge from `head` is watched for pushes. Only the session's session branch and those
/// named after it ([`crate::github::names::is_guarded_branch`]) are pushed to through sloppod alone, so only their
/// pushes all go through the push guard, which turns auto-merge off and rechecks them. A branch granted to it (ADR 2,
/// 2026-12-09), such as Renovate's or one it named itself, is pushed to on GitHub too, so it's watched like any other.
fn watches_head(session: &SessionContext, repo: &str, head: &str) -> bool {
    !crate::github::names::is_guarded_branch(session, repo, head)
}

#[cfg(test)]
mod watching {
    use serde_json::json;
    use sloppod_contracts::{Grant, SessionContext};

    fn session(grants: Vec<Grant>) -> SessionContext {
        SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants,
            role: Default::default(),
        }
    }

    #[test]
    fn only_the_sessions_own_branches_go_unwatched() {
        let renovate = Grant::new(
            "branch",
            json!({"repo": "o/r", "branch": "renovate/rust-1.x", "force": false, "pull": 3}),
        );
        let s = session(vec![
            Grant::new(
                "repo",
                json!({"repo": "o/r", "access": "rw", "branch": "sloppod/1234abcd"}),
            ),
            renovate.clone(),
        ]);
        assert!(!super::watches_head(&s, "o/r", "sloppod/1234abcd"));
        assert!(!super::watches_head(&s, "o/r", "sloppod/1234abcd-fix"));
        // A granted branch, such as Renovate's, is pushed to outside sloppod too.
        assert!(super::watches_head(&s, "o/r", "renovate/rust-1.x"));
        // Where the session names its branches, every branch is watched, even one it asked for as new: the user pushes
        // to it on GitHub too.
        let s = session(vec![
            Grant::new(
                "repo",
                json!({"repo": "o/r", "access": "rw", "branches": "named"}),
            ),
            Grant::new(
                "branch",
                json!({"repo": "o/r", "branch": "feat/x", "force": false, "exists": false}),
            ),
            Grant::new(
                "branch",
                json!({"repo": "o/r", "branch": "feat/y", "force": false, "exists": true}),
            ),
            renovate,
        ]);
        assert!(super::watches_head(&s, "o/r", "feat/x"));
        assert!(super::watches_head(&s, "o/r", "feat/y"));
        assert!(super::watches_head(&s, "o/r", "renovate/rust-1.x"));
    }
}
