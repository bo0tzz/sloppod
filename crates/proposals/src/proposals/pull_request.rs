//! Opening pull requests from the session's branches: one, or a stack of them (ADR 3).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::{
    Error, Followed, Manifest, ProposalKind, Repinned, RepoGrant, Result, ReviewSubject,
    SessionContext, ToolSpec,
};

use sloppod_contracts::forge::{forge_of, is_hosted};

use super::acting::{Acting, github_only};
use super::merge::ForgejoMerge;
use super::{branch_detail, err, head_branch, target_repo};
use crate::credentials::Credentials;
use crate::github::{AutoMerge, GitHubApp, Held, MergeTarget, PushLog, StackMerge};

/// Why auto-merge isn't set with a pull request from `head`, if it isn't: the push guard keeps auto-merge to the
/// reviewed change only for pushes through sloppod, and a branch granted to the session (ADR 2, 2026-12-09) takes
/// pushes on GitHub too. `propose_merge` sets one to merge and watches its head for those.
fn granted_head(session: &SessionContext, repo: &str, head: &str) -> Option<String> {
    (!crate::github::names::is_guarded_branch(session, repo, head)).then(|| {
        format!(
            "`{head}` is granted to you, not a session branch, so auto-merge isn't set with it: it can be pushed to \
             on {}, where sloppod doesn't see the push. Once it's open, set it to merge with `propose_merge`",
            forge_of(repo)
        )
    })
}

/// A pull request's description, wherever a tool writes one. Agents wrote "Completes #64" (the work graph's word, #725), which
/// GitHub doesn't close an issue on.
pub(super) const BODY: &str = "Description (Markdown). To close an issue when it merges into the default branch, write \
                               `Closes #N` (or `Fixes`, `Resolves`); GitHub ignores other words, such as `Completes`";

/// What to do in place of a stack where there are none.
const STACK_INSTEAD: &str = "propose each pull request with propose_pull_request, each onto the branch below it, and \
                             each once the one below has merged";

/// Followed on a forge that doesn't move a pull request off a base that merged (ADR 40): one whose base is gone is held
/// for its author, who proposes it again onto where that went.
async fn base_gone(
    forge: &dyn sloppod_contracts::forge::Forge,
    payload: &Value,
    repo: &str,
    base: &str,
) -> Result<Option<Followed>> {
    if forge.branch_exists(repo, base).await? {
        return Ok(None);
    }
    let why = format!(
        "`{base}` is gone from {repo}, and on a {} sloppod doesn't follow a base that merged: withdraw this and \
         propose it again onto the branch `{base}` merged into",
        forge_of(repo)
    );
    Ok(Some(Followed {
        payload: payload.clone(),
        note: why.clone(),
        same_change: false,
        conflict: None,
        held: Some(why),
    }))
}

pub struct PullRequest {
    credentials: Arc<Credentials>,
    pushes: Arc<dyn PushLog>,
}

impl PullRequest {
    pub fn new(credentials: Arc<Credentials>, pushes: Arc<dyn PushLog>) -> Self {
        Self {
            credentials,
            pushes,
        }
    }

    /// What reads the comparison and opens the PR: the identity the session acts with on `repo` (ADR 29), on its
    /// forge (ADR 40).
    async fn app(&self, session: &SessionContext, repo: &str) -> Result<Acting> {
        super::acting_for(&self.credentials, session, repo).await
    }

    /// The payload a human reviews, pinned where its branch is now, or why it can't be.
    async fn pin(
        &self,
        session: &SessionContext,
        arguments: Value,
    ) -> Result<std::result::Result<Value, Unpinned>> {
        let RepoGrant { repo, .. } = target_repo(session, arguments["repo"].as_str())?;
        let head = head_branch(session, repo, arguments["head"].as_str())?;
        if arguments["auto_merge"].as_bool() == Some(true)
            && let Some(why) = granted_head(session, repo, head)
        {
            return Err(Error::new(why));
        }
        let app = self.app(session, repo).await?;
        let title = arguments["title"].as_str().filter(|t| !t.trim().is_empty());
        let Some(title) = title else {
            return Err(Error::new("a title is required"));
        };
        let default = app.forge().default_branch(repo).await?;
        let base = arguments["base"].as_str().unwrap_or(&default).to_owned();
        let base = super::current_base(app.forge(), session, repo, base).await?;
        let head_sha = match pin_layers(&app, repo, &base, &[head.to_owned()]).await? {
            Ok(pins) => pins.into_iter().next().unwrap_or_default(),
            Err(unpinned) => return Ok(Err(unpinned)),
        };
        let payload = json!({
            "repo": repo,
            "base": base,
            "default_branch": default,
            "head": head,
            "head_sha": head_sha,
            "title": title,
            "body": arguments["body"].as_str().unwrap_or_default(),
            "draft": arguments["draft"].as_bool().unwrap_or(false),
        });
        edit_pull_request(
            &payload,
            &json!({"auto_merge": arguments["auto_merge"].as_bool().unwrap_or(false)}),
        )
        .map(Ok)
    }
}

#[async_trait]
impl ProposalKind for PullRequest {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("github")
    }

    fn kind(&self) -> String {
        "github.pr.create".into()
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "propose_pull_request".into(),
            description: "Propose opening a pull request from your session branch, or from a branch named after it \
                          (`<session branch>-<name>`) or granted to you, so several pull requests can be open at once. Push your \
                          commits first. Pushing more while it's pending moves it to the new commits; if it was reviewed, that \
                          holds it from the user until you call request_review: don't withdraw it for that. A human reviews \
                          the title, body and diff; once approved, sloppod opens the PR. Changes that build on each \
                          other go through propose_stack instead. If `base` is another branch whose pull request \
                          merges meanwhile, this one follows it by itself, and you're told: don't withdraw it for \
                          that. A PR onto another branch doesn't merge by itself until that branch has merged and \
                          it's on the default branch. Returns the proposal's id; check it with get_proposal."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Pull request title"},
                    "body": {"type": "string", "description": BODY},
                    "repo": {"type": "string", "description": "Repository as owner/name (host/owner/name off GitHub); needed when the session can push to more than one"},
                    "base": {"type": "string", "description": "Branch to merge into; defaults to the repository's default branch"},
                    "head": {"type": "string", "description": "Branch to open it from: the session branch (the default), `<session branch>-<name>` or a branch granted to you"},
                    "draft": {"type": "boolean", "description": "Open as a draft", "default": false},
                    "auto_merge": {"type": "boolean", "description": "Ask for the PR to merge by itself once its required checks pass; the reviewer decides. Not for a draft", "default": false},
                    "from_sub_session": {"type": "string", "description": "The id of the sub-session whose passed report this work comes from: its reviewer, who knows the work, reviews what changed since it passed instead of the whole change. Needs review"},
                    "review": {"type": "boolean", "description": "Have another model review it before a human sees it; its findings come back to you", "default": false},
                },
                "required": ["title", "body"],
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
            "pull request \"{}\" on {}",
            payload["title"].as_str().unwrap_or_default(),
            payload["repo"].as_str().unwrap_or_default()
        )
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        self.pin(session, arguments).await?.map_err(|unpinned| {
            Error::new(match unpinned {
                Unpinned::Empty { head, onto } => format!(
                    "`{head}` has no commits that aren't on `{onto}`; commit and `git push origin HEAD:{head}` first"
                ),
                Unpinned::Unstacked(why) => why,
            })
        })
    }

    async fn prepare_again(&self, session: &SessionContext, payload: Value) -> Result<Repinned> {
        Ok(match self.pin(session, payload).await? {
            Ok(payload) => Repinned::Pinned(payload),
            Err(unpinned) => Repinned::Held(unpinned.held(true)),
        })
    }

    fn proposed_note(&self, payload: &Value) -> Option<String> {
        let base = payload["base"].as_str()?;
        let default = payload["default_branch"].as_str()?;
        let repo = payload["repo"].as_str().unwrap_or_default();
        (base != default).then(|| {
            if is_hosted(repo) {
                return format!(
                    "It's onto `{base}`, not `{default}`: once open, it isn't set to merge, even if that's asked for. \
                     Once `{base}` has merged and it's onto `{default}`, propose_merge sets it to merge."
                );
            }
            format!(
                "It's onto `{base}`, not `{default}`: once open, it won't merge by itself until `{base}` has merged \
                 and GitHub has moved it onto `{default}`. Changes that build on each other go through \
                 propose_stack, which merges them together."
            )
        })
    }

    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        branch_detail(self.app(session, repo).await?.forge(), payload).await
    }

    /// Its base merging is followed here; a push to it, or its branch emptied, by `prepare_again`.
    async fn follow(&self, session: &SessionContext, payload: &Value) -> Result<Option<Followed>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let (Some(base), Some(head), Some(head_sha)) = (
            payload["base"].as_str(),
            payload["head"].as_str(),
            payload["head_sha"].as_str(),
        ) else {
            return Ok(None);
        };
        let app = match self.app(session, repo).await? {
            Acting::GitHub(app) => app,
            forgejo => return base_gone(forgejo.forge(), payload, repo, base).await,
        };
        let Some(followed) = follow_base(&app, repo, base, head, head_sha).await? else {
            return Ok(None);
        };
        if let Some(conflict) = followed.conflict {
            return Ok(Some(conflicting(
                payload,
                followed.base,
                followed.note,
                conflict,
            )));
        }
        let mut arguments = payload.clone();
        arguments["base"] = json!(followed.base);
        let payload_now = match self.pin(session, arguments).await? {
            Ok(pinned) => pinned,
            Err(unpinned) => {
                return Ok(Some(held_after(
                    payload,
                    &followed.note,
                    unpinned.held(true),
                )));
            }
        };
        // A push since the comparison is a change nobody has looked at.
        let same_change =
            followed.same_change && payload_now["head_sha"] == followed.head_sha.as_str();
        Ok(Some(Followed {
            payload: payload_now,
            note: followed.note,
            same_change,
            conflict: None,
            held: None,
        }))
    }

    async fn conflict(&self, session: &SessionContext, payload: &Value) -> Result<Option<String>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let (Some(base), Some(head), Some(head_sha)) = (
            payload["base"].as_str(),
            payload["head"].as_str(),
            payload["head_sha"].as_str(),
        ) else {
            return Ok(None);
        };
        conflict_with_base(&self.app(session, repo).await?, repo, base, head, head_sha).await
    }

    async fn touched_paths(
        &self,
        session: &SessionContext,
        payload: &Value,
    ) -> Result<Option<Vec<String>>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let app = self.app(session, repo).await?;
        touched(&app, repo, &payload["base"], &payload["head_sha"]).await
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        edit_pull_request(payload, edits)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let request = json!({
            "title": payload["title"],
            "body": payload["body"],
            "head": payload["head"],
            "base": payload["base"],
            "draft": payload["draft"],
        });
        let repo = payload["repo"].as_str().unwrap_or_default();
        let head = payload["head"].as_str().unwrap_or_default();
        // Before the head is read: a scheduled merge on a Forgejo is checked against the pushes since.
        let since = if is_hosted(repo) {
            Some(self.pushes.mark().await.map_err(err)?)
        } else {
            None
        };
        let acting = self.app(session, repo).await?;
        let reviewed = payload["head_sha"].as_str().unwrap_or_default();
        let current = acting.forge().branch_sha(repo, head).await?;
        if current != reviewed {
            return Err(Error::new(format!(
                "`{head}` has moved since it was proposed (from {reviewed:.7} to {current:.7}), so the pull request \
                 wasn't opened; propose it again so the new commits get reviewed"
            )));
        }
        // A runtime restart can carry out an approved proposal again; reuse the pull request it already opened.
        let existing = acting
            .open_pull(repo, head, payload["base"].as_str().unwrap_or_default())
            .await
            .map_err(err)?;
        let mut result = match existing {
            Some(pull) => pull,
            None => acting.create_pull(repo, &request).await.map_err(err)?,
        };
        if payload["auto_merge"].as_bool() != Some(true) {
            return Ok(result);
        }
        // An edit can ask for it too: it isn't set all the same.
        if let Some(why) = target_repo(session, Some(repo))
            .ok()
            .and_then(|own| granted_head(session, own.repo, head))
        {
            let url = result["url"].as_str().unwrap_or_default().to_owned();
            result["auto_merge"] = json!(false);
            result["message"] = json!(format!("{url} is open, and isn't set to merge: {why}."));
            return Ok(result);
        }
        let url = result["url"].as_str().unwrap_or_default().to_owned();
        let base = payload["base"].as_str().unwrap_or_default();
        let app = match acting {
            Acting::GitHub(app) => app,
            Acting::Forgejo(forgejo) => {
                let number = result["number"].as_u64().unwrap_or_default();
                let set = ForgejoMerge {
                    forgejo: &forgejo,
                    pushes: &*self.pushes,
                    repo,
                    number,
                    head,
                    reviewed,
                    since: since.unwrap_or_else(chrono::Utc::now),
                };
                return Ok(set.on_opening(base, result).await);
            }
        };
        // What a later push is compared with, to keep auto-merge on through a rebase (#106), and what's compared
        // once a pull request onto another branch is on the default branch (#531).
        match app.diff_to(repo, base, reviewed).await {
            Ok(diff) => {
                if let Some(fingerprint) = crate::rebases::fingerprint(&diff) {
                    result["fingerprint"] = json!(fingerprint);
                }
            }
            Err(e) => tracing::warn!(%repo, error = %e, "fingerprinting a pull request"),
        }
        // Set to merge into another branch, it could merge just after that branch did, before GitHub moves it onto
        // the default branch, and be lost on the deleted branch (#531). Not knowing the default branch, it waits too.
        let onto_default = match app.default_branch(repo).await {
            Ok(default) => default == base,
            Err(e) => {
                tracing::warn!(%repo, error = %e, "reading the default branch");
                false
            }
        };
        if !onto_default {
            result["auto_merge"] = json!(false);
            result["auto_merge_waits"] = json!(true);
            result["message"] = json!(format!(
                "{url} is open onto `{base}`, and isn't set to merge yet: once `{base}` has merged and GitHub has \
                 moved it onto the default branch, sloppod sets it to merge once its checks pass, if its change is \
                 still the one that was reviewed, and tells you."
            ));
            return Ok(result);
        }
        let message = match app
            .enable_auto_merge(
                repo,
                result["node_id"].as_str().unwrap_or_default(),
                reviewed,
                true,
            )
            .await
        {
            Ok(AutoMerge::Set) => {
                result["auto_merge"] = json!(true);
                format!("{url} is open and merges once its required checks pass.")
            }
            Ok(AutoMerge::Merged) => {
                result["auto_merge"] = json!(false);
                result["merged"] = json!(true);
                format!("{url} was opened and merged: its required checks had already passed.")
            }
            Err(e) => {
                result["auto_merge"] = json!(false);
                format!(
                    "{url} is open; auto-merge couldn't be turned on ({e}), so it needs merging by hand. {}",
                    crate::pulls::TELL_THE_USER
                )
            }
        };
        result["message"] = json!(message);
        Ok(result)
    }
}

/// Several pull requests that build on each other, opened together and linked as a stack on GitHub.
pub struct Stack {
    credentials: Arc<Credentials>,
    pushes: Arc<dyn PushLog>,
}

impl Stack {
    pub fn new(credentials: Arc<Credentials>, pushes: Arc<dyn PushLog>) -> Self {
        Self {
            credentials,
            pushes,
        }
    }

    /// The identity the session acts with on `repo`, on GitHub: stacks are GitHub's alone.
    async fn app(&self, session: &SessionContext, repo: &str) -> Result<Acting> {
        if is_hosted(repo) {
            return Err(github_only(repo, "stacks of pull requests", STACK_INSTEAD));
        }
        super::acting_for(&self.credentials, session, repo).await
    }

    async fn github(&self, session: &SessionContext, repo: &str) -> Result<Arc<GitHubApp>> {
        if is_hosted(repo) {
            return Err(github_only(repo, "stacks of pull requests", STACK_INSTEAD));
        }
        super::github_for(&self.credentials, session, repo).await
    }

    /// The payload a human reviews, every layer pinned where its branch is now, or why they can't be.
    async fn pin(
        &self,
        session: &SessionContext,
        arguments: Value,
    ) -> Result<std::result::Result<Value, Unpinned>> {
        let RepoGrant { repo, .. } = target_repo(session, arguments["repo"].as_str())?;
        if is_hosted(repo) {
            return Err(github_only(repo, "stacks of pull requests", STACK_INSTEAD));
        }
        let requested = stack_layers(&arguments);
        if requested.len() < 2 {
            return Err(Error::new(
                "a stack has at least two pull requests; propose a single one with propose_pull_request",
            ));
        }
        let app = self.app(session, repo).await?;
        let base = match arguments["base"].as_str() {
            Some(base) => base.to_owned(),
            None => app.forge().default_branch(repo).await?,
        };
        let base = super::current_base(app.forge(), session, repo, base).await?;
        let mut heads: Vec<String> = Vec::new();
        for requested in requested {
            let head = head_branch(session, repo, requested["head"].as_str())?.to_owned();
            if arguments["auto_merge"].as_bool() == Some(true)
                && let Some(why) = granted_head(session, repo, &head)
            {
                return Err(Error::new(why));
            }
            if head == base || heads.contains(&head) {
                return Err(Error::new(format!("`{head}` is in the stack twice")));
            }
            heads.push(head);
        }
        let pins = match pin_layers(&app, repo, &base, &heads).await? {
            Ok(pins) => pins,
            Err(unpinned) => return Ok(Err(unpinned)),
        };
        let mut onto = base.as_str();
        let mut layers = Vec::new();
        for ((requested, head), head_sha) in requested.iter().zip(&heads).zip(pins) {
            layers.push(edit_pull_request(
                &json!({
                    "head": head,
                    "base": onto,
                    "head_sha": head_sha,
                    "draft": requested["draft"].as_bool().unwrap_or(false),
                }),
                &json!({"title": requested["title"], "body": requested["body"].as_str().unwrap_or_default()}),
            )?);
            onto = head;
        }
        let payload = json!({
            "repo": repo,
            "base": base,
            "pull_requests": layers,
        });
        edit_stack(
            &payload,
            &json!({"auto_merge": arguments["auto_merge"].as_bool().unwrap_or(false)}),
        )
        .map(Ok)
    }
}

/// The files a change from `base` to the commit `head_sha` touches, from the same diff its fingerprint is taken from.
async fn touched(
    app: &Acting,
    repo: &str,
    base: &Value,
    head_sha: &Value,
) -> Result<Option<Vec<String>>> {
    let (Some(base), Some(head_sha)) = (base.as_str(), head_sha.as_str()) else {
        return Err(Error::new("the proposal doesn't say what it changes"));
    };
    let diff = app.diff_to(repo, base, head_sha).await.map_err(err)?;
    crate::rebases::paths(&diff)
        .map(Some)
        .ok_or_else(|| Error::new("a file name in the diff couldn't be read"))
}

/// What's wrong with a stack whose layers, `{head, head_sha}` bottom first, don't each have the commit of the one below:
/// a stack is reviewed at its top, which covers the layers below only if it has their commits.
async fn unstacked(app: &GitHubApp, repo: &str, layers: &[Value]) -> Result<Option<String>> {
    let pin = |layer: &Value, key: &str| layer[key].as_str().unwrap_or_default().to_owned();
    for pair in layers.windows(2) {
        let (lower, upper) = (&pair[0], &pair[1]);
        if !app
            .contains(repo, &pin(upper, "head_sha"), &pin(lower, "head_sha"))
            .await
            .map_err(err)?
        {
            return Ok(Some(format!(
                "`{}` doesn't have the latest commit of `{}`, the branch below it, so a review of the stack's top \
                 wouldn't cover it; rebase the stack (`gh stack rebase`) and push it",
                pin(upper, "head"),
                pin(lower, "head")
            )));
        }
    }
    Ok(None)
}

/// A proposal whose base merged onto `base`, which it conflicts with: it's withdrawn for that (#535), before it's
/// prepared again, which could fail for another reason and leave the conflict unfound.
fn conflicting(payload: &Value, base: String, note: String, conflict: String) -> Followed {
    let mut payload = payload.clone();
    payload["base"] = json!(base);
    Followed {
        payload,
        note,
        same_change: false,
        conflict: Some(conflict),
        held: None,
    }
}

/// Why branches proposed together couldn't be pinned where they are now.
#[derive(Debug, PartialEq)]
enum Unpinned {
    /// `head` has no commits that aren't on `onto`, what it's proposed onto.
    Empty { head: String, onto: String },
    /// They're out of step, as `unstacked` says.
    Unstacked(String),
}

impl Unpinned {
    /// Why it's held for its author when it's followed: following it again would only find the same.
    fn held(self, single: bool) -> String {
        match self {
            Unpinned::Empty { head, onto } => {
                let what = if single {
                    "there's nothing left to propose; withdraw it"
                } else {
                    "it has nothing to add to the stack; take it out (withdraw and propose the stack again) or commit to it"
                };
                format!("`{head}` has no commits that aren't on `{onto}` any more, so {what}")
            }
            Unpinned::Unstacked(why) => why,
        }
    }
}

/// Pins `heads`, bottom first, each onto the one below and the first onto `base`: the commit each is at, from one
/// comparison per branch, or why they can't be pinned. Proposing, following a push and following a merged base all
/// look through this, once per look.
async fn pin_layers(
    app: &Acting,
    repo: &str,
    base: &str,
    heads: &[String],
) -> Result<std::result::Result<Vec<String>, Unpinned>> {
    let mut onto = base;
    let mut layers = Vec::new();
    for head in heads {
        let comparison = match app {
            Acting::GitHub(app) => app.compare(repo, onto, head).await.map_err(err)?,
            Acting::Forgejo(_) => {
                app.forge()
                    .compare(repo, onto, head)
                    .await?
                    .ok_or_else(|| {
                        Error::new(format!(
                            "`{head}` or `{onto}` isn't on {repo}; push it first"
                        ))
                    })?
            }
        };
        if comparison.ahead_by == 0 {
            return Ok(Err(Unpinned::Empty {
                head: head.clone(),
                onto: onto.to_owned(),
            }));
        }
        layers.push(json!({"head": head, "head_sha": comparison.head_sha}));
        onto = head;
    }
    if layers.len() > 1 {
        let app = app.github(repo, "stacks of pull requests", STACK_INSTEAD)?;
        if let Some(why) = unstacked(app, repo, &layers).await? {
            return Ok(Err(Unpinned::Unstacked(why)));
        }
    }
    Ok(Ok(layers
        .iter()
        .map(|l| l["head_sha"].as_str().unwrap_or_default().to_owned())
        .collect()))
}

/// A proposal followed onto a new base that couldn't be pinned there: held for its author on what it was, told both.
fn held_after(payload: &Value, followed: &str, why: String) -> Followed {
    Followed {
        payload: payload.clone(),
        note: format!("{followed}; {why}"),
        same_change: false,
        conflict: None,
        held: Some(why),
    }
}

pub(super) fn stack_layers(payload: &Value) -> &[Value] {
    payload["pull_requests"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The whole stack at once: from its base to the top branch, with every layer's title and description.
fn stack_review_subject(payload: &Value) -> Option<ReviewSubject> {
    let layers = stack_layers(payload);
    let top = layers.last()?;
    let body = layers
        .iter()
        .enumerate()
        .map(|(i, l)| {
            format!(
                "## {}. {} (`{}` into `{}`)\n\n{}",
                i + 1,
                l["title"].as_str().unwrap_or_default(),
                l["head"].as_str().unwrap_or_default(),
                l["base"].as_str().unwrap_or_default(),
                l["body"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(ReviewSubject {
        repo: payload["repo"].as_str()?.to_owned(),
        base: payload["base"].as_str()?.to_owned(),
        head: top["head"].as_str()?.to_owned(),
        head_sha: top["head_sha"].as_str()?.to_owned(),
        title: format!("a stack of {} pull requests", layers.len()),
        body,
        describes_change: true,
        whole: false,
    })
}

/// Applies edits `{pull_requests: [{title?, body?}]}`, by position, to a stack's pull requests.
fn edit_stack(payload: &Value, edits: &Value) -> Result<Value> {
    let mut payload = payload.clone();
    if let Some(value) = edits.get("auto_merge") {
        let auto_merge = value
            .as_bool()
            .ok_or_else(|| Error::new("`auto_merge` must be true or false"))?;
        // A draft in the stack holds up the layers above it, so the stack isn't set to merge.
        let draft = payload["pull_requests"]
            .as_array()
            .is_some_and(|layers| layers.iter().any(|l| l["draft"] == true));
        payload["auto_merge"] = json!(auto_merge && !draft);
    }
    let Some(edits) = edits.get("pull_requests") else {
        return Ok(payload);
    };
    let edits = edits
        .as_array()
        .ok_or_else(|| Error::new("`pull_requests` must be a list"))?;
    let layers = payload["pull_requests"]
        .as_array_mut()
        .ok_or_else(|| Error::new("the stack has no pull requests"))?;
    if edits.len() > layers.len() {
        return Err(Error::new("more edits than pull requests in the stack"));
    }
    for (layer, edit) in layers.iter_mut().zip(edits) {
        *layer = edit_pull_request(layer, edit)?;
    }
    Ok(payload)
}

#[async_trait]
impl ProposalKind for Stack {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("github")
    }

    fn kind(&self) -> String {
        "github.stack.create".into()
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "propose_stack".into(),
            description: "Propose a stack of pull requests that build on each other, e.g. branches managed with \
                          `gh stack`: each one merges into the branch below it, the bottom one into the base. \
                          Push every branch first. Pushing more while it's pending moves it to the new commits; if it was reviewed, \
                          that holds it from the user until you call request_review: don't withdraw it for that. They come \
                          from your session branch, branches named after it or branches granted to you. A human reviews them together; \
                          once approved, sloppod opens them and links them as a stack on GitHub (GitHub only: a Forgejo has no stacks). If `base` is \
                          another branch whose pull request merges meanwhile, the stack follows it by itself, and \
                          you're told: don't withdraw it for that. Returns the proposal's id; check it with \
                          get_proposal."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "Repository as owner/name (host/owner/name off GitHub); needed when the session can push to more than one"},
                    "base": {"type": "string", "description": "Branch the bottom pull request merges into; defaults to the repository's default branch"},
                    "pull_requests": {
                        "type": "array",
                        "description": "The stack, bottom first; at least two",
                        "minItems": 2,
                        "items": {
                            "type": "object",
                            "properties": {
                                "head": {"type": "string", "description": "Branch: the session branch or `<session branch>-<name>`"},
                                "title": {"type": "string"},
                                "body": {"type": "string", "description": BODY},
                                "draft": {"type": "boolean", "default": false},
                            },
                            "required": ["head", "title", "body"],
                        },
                    },
                    "auto_merge": {"type": "boolean", "description": "Ask for the whole stack to merge by itself once its required checks pass; the reviewer decides. Not for a stack with a draft in it", "default": false},
                    "from_sub_session": {"type": "string", "description": "The id of the sub-session whose passed report this work comes from: its reviewer, who knows the work, reviews what changed since it passed instead of the whole change. Needs review"},
                    "review": {"type": "boolean", "description": "Have another model review the stack before a human sees it; its findings come back to you", "default": false},
                },
                "required": ["pull_requests"],
            }),
        }
    }

    fn target(&self, payload: &Value) -> Option<String> {
        payload["repo"].as_str().map(str::to_owned)
    }

    fn review_subject(&self, payload: &Value) -> Option<ReviewSubject> {
        stack_review_subject(payload)
    }

    fn summary(&self, payload: &Value) -> String {
        let layers = stack_layers(payload);
        format!(
            "stack of {} pull requests on {}, from \"{}\"",
            layers.len(),
            payload["repo"].as_str().unwrap_or_default(),
            layers
                .first()
                .and_then(|l| l["title"].as_str())
                .unwrap_or_default()
        )
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        self.pin(session, arguments).await?.map_err(|unpinned| {
            Error::new(match unpinned {
                Unpinned::Empty { head, onto } => format!(
                    "`{head}` has no commits that aren't on `{onto}`; commit and push it first"
                ),
                Unpinned::Unstacked(why) => why,
            })
        })
    }

    /// A stack whose branch emptied, or whose branches moved out of step (a lower one before the ones above it were
    /// restacked on it), is held for its author: preparing it again would fail at every look, and approving it as it
    /// was would too.
    async fn prepare_again(&self, session: &SessionContext, payload: Value) -> Result<Repinned> {
        Ok(match self.pin(session, payload).await? {
            Ok(payload) => Repinned::Pinned(payload),
            Err(unpinned) => Repinned::Held(unpinned.held(false)),
        })
    }

    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let app = self.github(session, repo).await?;
        let mut layers = Vec::new();
        for layer in stack_layers(payload) {
            let comparison = app
                .compare(
                    repo,
                    layer["base"].as_str().unwrap_or_default(),
                    layer["head_sha"].as_str().unwrap_or_default(),
                )
                .await
                .map_err(err)?;
            layers.push(json!({
                "diff": comparison.diff,
                "commits": comparison.commits.iter().map(|(sha, message)| json!({"sha": sha, "message": message})).collect::<Vec<_>>(),
            }));
        }
        Ok(json!({"layers": layers}))
    }

    /// Only the bottom pull request's base can merge before the stack is opened; the layers above stay on theirs. That
    /// is followed here; a push to any layer, a layer emptied or layers out of step, by `prepare_again`.
    async fn follow(&self, session: &SessionContext, payload: &Value) -> Result<Option<Followed>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let layers = stack_layers(payload);
        let (Some(base), Some(bottom)) = (payload["base"].as_str(), layers.first()) else {
            return Ok(None);
        };
        let app = self.github(session, repo).await?;
        let Some(followed) = follow_base(
            &app,
            repo,
            base,
            bottom["head"].as_str().unwrap_or_default(),
            bottom["head_sha"].as_str().unwrap_or_default(),
        )
        .await?
        else {
            return Ok(None);
        };
        if let Some(conflict) = followed.conflict {
            return Ok(Some(conflicting(
                payload,
                followed.base,
                followed.note,
                conflict,
            )));
        }
        let mut arguments = payload.clone();
        arguments["base"] = json!(followed.base);
        // After a squash the new base is merged into the bottom branch, which the ones above it don't have yet.
        let prepared = match self.pin(session, arguments).await? {
            Ok(prepared) => prepared,
            Err(unpinned) => {
                return Ok(Some(held_after(
                    payload,
                    &followed.note,
                    unpinned.held(false),
                )));
            }
        };
        let same_change = followed.same_change && pins_held(payload, &prepared, &followed.head_sha);
        Ok(Some(Followed {
            payload: prepared,
            note: followed.note,
            same_change,
            conflict: None,
            held: None,
        }))
    }

    /// Only the bottom pull request's base moves by itself; the layers above are the session's own branches.
    async fn conflict(&self, session: &SessionContext, payload: &Value) -> Result<Option<String>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let (Some(base), Some(bottom)) = (payload["base"].as_str(), stack_layers(payload).first())
        else {
            return Ok(None);
        };
        let (Some(head), Some(head_sha)) = (bottom["head"].as_str(), bottom["head_sha"].as_str())
        else {
            return Ok(None);
        };
        let app = Acting::GitHub(self.github(session, repo).await?);
        conflict_with_base(&app, repo, base, head, head_sha).await
    }

    /// The whole stack's: from its base to its top layer.
    async fn touched_paths(
        &self,
        session: &SessionContext,
        payload: &Value,
    ) -> Result<Option<Vec<String>>> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let top = stack_layers(payload)
            .last()
            .map_or(&Value::Null, |top| &top["head_sha"]);
        let app = Acting::GitHub(self.github(session, repo).await?);
        touched(&app, repo, &payload["base"], top).await
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        edit_stack(payload, edits)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let started = self.pushes.mark().await.map_err(err)?;
        let repo = payload["repo"].as_str().unwrap_or_default();
        let app = self.github(session, repo).await?;
        let layers = stack_layers(payload);
        // Nothing is opened unless every branch is still at the commit that was reviewed.
        for layer in layers {
            let head = layer["head"].as_str().unwrap_or_default();
            let reviewed = layer["head_sha"].as_str().unwrap_or_default();
            let current = app.branch_sha(repo, head).await.map_err(err)?;
            if current != reviewed {
                return Err(Error::new(format!(
                    "`{head}` has moved since it was proposed (from {reviewed:.7} to {current:.7}), so nothing \
                     was opened; propose the stack again so the new commits get reviewed"
                )));
            }
        }
        let mut pulls = Vec::new();
        for layer in layers {
            let head = layer["head"].as_str().unwrap_or_default();
            let base = layer["base"].as_str().unwrap_or_default();
            // A runtime restart can carry out an approved proposal again; reuse what it already opened.
            let pull = match app.open_pull(repo, head, base).await.map_err(err)? {
                Some(pull) => pull,
                None => app
                    .create_pull(
                        repo,
                        &json!({
                            "title": layer["title"],
                            "body": layer["body"],
                            "head": head,
                            "base": base,
                            "draft": layer["draft"],
                        }),
                    )
                    .await
                    .map_err(err)?,
            };
            pulls.push(pull);
        }
        let numbers: Vec<u64> = pulls.iter().filter_map(|p| p["number"].as_u64()).collect();
        let urls: Vec<&str> = pulls.iter().filter_map(|p| p["url"].as_str()).collect();
        // An earlier attempt may have linked them already.
        let top = numbers.last().copied().unwrap_or_default();
        let linked = match app.stack_of(repo, top).await {
            Ok(Some(stack)) => Ok(stack),
            Ok(None) => app.link_stack(repo, &numbers).await,
            Err(e) => Err(e),
        };
        let mut message = match &linked {
            Ok(stack) => format!("Opened {} as stack #{stack}.", urls.join(", ")),
            Err(e) => format!(
                "Opened {}, but linking them as a stack failed ({e}); each one still merges into the one below.",
                urls.join(", ")
            ),
        };
        let mut auto_merge = false;
        // An edit can ask for it with a granted branch in the stack: it isn't set all the same.
        let granted = target_repo(session, Some(repo)).ok().and_then(|own| {
            layers.iter().find_map(|l| {
                granted_head(session, own.repo, l["head"].as_str().unwrap_or_default())
            })
        });
        if let (Some(true), Some(why)) = (payload["auto_merge"].as_bool(), &granted) {
            message.push_str(&format!(" It isn't set to merge: {why}."));
        } else if payload["auto_merge"].as_bool() == Some(true) {
            // Auto-merge on the top pull request covers the whole stack, so only a linked stack gets it.
            let pinned: Vec<(&str, &str)> = layers
                .iter()
                .map(|l| {
                    (
                        l["head"].as_str().unwrap_or_default(),
                        l["head_sha"].as_str().unwrap_or_default(),
                    )
                })
                .collect();
            message.push_str(&match (&linked, pulls.last()) {
                (Ok(stack), Some(top)) => match app
                    .auto_merge_stack(
                        repo,
                        &StackMerge {
                            stack: *stack,
                            pulls: &numbers,
                            top_node_id: top["node_id"].as_str().unwrap_or_default(),
                            layers: &pinned,
                        },
                        &*self.pushes,
                        started,
                    )
                    .await
                {
                    Ok(()) => {
                        auto_merge = true;
                        " The stack merges once its required checks pass.".to_owned()
                    }
                    Err(e) => format!(
                        " Auto-merge couldn't be turned on ({e}), so it needs merging by hand. {}",
                        crate::pulls::TELL_THE_USER
                    ),
                },
                _ => " Without a linked stack, auto-merge stays off.".to_owned(),
            });
        }
        Ok(json!({
            "pull_requests": pulls,
            "stack": linked.ok(),
            "auto_merge": auto_merge,
            "message": message,
        }))
    }
}

/// Whether a stack prepared again after its base moved pins what was compared: its bottom at `bottom`, the commit its
/// change was fingerprinted at, and every layer above where it was proposed. A push to any is unreviewed.
fn pins_held(proposed: &Value, prepared: &Value, bottom: &str) -> bool {
    let pins = |payload| {
        stack_layers(payload)
            .iter()
            .map(|l| l["head_sha"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    let mut expected = pins(proposed);
    if let Some(first) = expected.first_mut() {
        *first = bottom.to_owned();
    }
    pins(prepared) == expected
}

/// A base branch that merged and is gone, followed to where it went.
#[derive(Debug, PartialEq)]
struct MovedBase {
    /// The branch it merged into: still there, unless that merged too, as a stack merging from the bottom up does.
    base: String,
    /// The old base's last commit, as it merged.
    merged_sha: String,
    /// The pull requests it took, the old base's first.
    pulls: Vec<u64>,
}

/// How many merged branches deep a base is followed.
const FOLLOW_DEPTH: usize = 8;

/// Where `base` went: `None` while it's there, or when it's gone without being merged, which leaves nothing to follow.
async fn moved_base(app: &GitHubApp, repo: &str, base: &str) -> Result<Option<MovedBase>> {
    if app.branch_exists(repo, base).await.map_err(err)? {
        return Ok(None);
    }
    let mut branch = base.to_owned();
    let mut merged_sha = None;
    let mut pulls = Vec::new();
    for _ in 0..FOLLOW_DEPTH {
        let Some(pull) = app.merged_pull_from(repo, &branch).await.map_err(err)? else {
            return Ok(None);
        };
        let (Some(into), Some(sha), Some(number)) = (
            pull["base"]["ref"].as_str(),
            pull["head"]["sha"].as_str(),
            pull["number"].as_u64(),
        ) else {
            return Ok(None);
        };
        merged_sha.get_or_insert_with(|| sha.to_owned());
        pulls.push(number);
        branch = into.to_owned();
        if app.branch_exists(repo, &branch).await.map_err(err)? {
            return Ok(merged_sha.map(|merged_sha| MovedBase {
                base: branch,
                merged_sha,
                pulls,
            }));
        }
    }
    Ok(None)
}

/// A pull request from `head`, proposed at `head_sha` onto `base`, moved off a base that merged and is gone onto
/// where it went, as GitHub retargets an open one (#141).
struct FollowedBase {
    base: String,
    note: String,
    /// Whether its diff at `head_sha` is still the one proposed, by `rebases::fingerprint`.
    same_change: bool,
    /// The commit of `head` that was compared: what preparing it again has to pin for `same_change` to hold.
    head_sha: String,
    /// What conflicts, when the new base couldn't be merged into `head`.
    conflict: Option<String>,
}

/// Follows a merged base. With a merge commit, what merged with it is in the new base's history and drops out of the
/// comparison by itself; squashed or rebased, it isn't, so the new base is merged into `head` to leave it out, as
/// `git merge` would. A conflict leaves that to the author.
async fn follow_base(
    app: &GitHubApp,
    repo: &str,
    base: &str,
    head: &str,
    head_sha: &str,
) -> Result<Option<FollowedBase>> {
    let Some(moved) = moved_base(app, repo, base).await? else {
        return Ok(None);
    };
    let new = moved.base.as_str();
    let pulls = moved
        .pulls
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut note = format!(
        "`{base}` merged into `{new}` ({pulls}) and is gone, so it now merges into `{new}`"
    );
    let mut tip = app.branch_sha(repo, head).await.map_err(err)?;
    let mut conflict = None;
    if !app
        .contains(repo, new, &moved.merged_sha)
        .await
        .map_err(err)?
    {
        let message = format!(
            "Merge {new} into {head}\n\n{base} was squashed or rebased into {new}; this leaves out its commits."
        );
        match app
            .merge_into(repo, head, new, &message)
            .await
            .map_err(err)?
        {
            Some(merged) => {
                note.push_str(&format!(
                    ". It was squashed or rebased, so sloppod merged `{new}` into `{head}` (now at {merged:.7}) to \
                     leave out what merged with it; pull before you push to `{head}` again"
                ));
                tip = merged;
            }
            None => {
                note.push_str(&format!(
                    ". It was squashed or rebased, and `{new}` conflicts with `{head}`, so the change still carries what \
                     merged with `{base}`: merge `{new}` into `{head}` yourself"
                ));
                conflict = Some(format!("`{head}` conflicts with `{new}`"));
            }
        }
    }
    let proposed = app
        .diff_to(repo, &moved.merged_sha, head_sha)
        .await
        .map_err(err)?;
    let now = app.diff_to(repo, new, &tip).await.map_err(err)?;
    let same_change = {
        let proposed = crate::rebases::fingerprint(&proposed);
        proposed.is_some() && proposed == crate::rebases::fingerprint(&now)
    };
    Ok(Some(FollowedBase {
        base: new.to_owned(),
        note,
        same_change,
        head_sha: tip,
        conflict,
    }))
}

/// What conflicts when `base` is merged into `head`, proposed at `head_sha` (#535).
async fn conflict_with_base(
    app: &Acting,
    repo: &str,
    base: &str,
    head: &str,
    head_sha: &str,
) -> Result<Option<String>> {
    let files = app.conflicts(repo, base, head_sha).await.map_err(err)?;
    if files.is_empty() {
        return Ok(None);
    }
    let files = files
        .iter()
        .map(|f| format!("`{f}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(format!("`{head}` conflicts with `{base}` in {files}")))
}

/// Where an open pull request onto another branch, which was approved to merge itself, stands (#531).
#[derive(Debug, PartialEq)]
pub enum Landing {
    /// Still onto another branch.
    Waiting,
    /// Merged or closed: nothing left to do.
    Gone,
    /// Open and set to merge already: by someone else, or by a worker of the watch that didn't get to tell it.
    AutoMerging,
    /// On the default branch with the change that was reviewed, and now set to merge. `note` says what moved, and
    /// `merged_in` whether that took a merge into the session's branch, which it has to pull.
    Merging { note: String, merged_in: bool },
    /// On the default branch, but auto-merge stays off: `note` says what moved, and `why` why it stays off.
    Off { note: String, why: String },
}

/// What [`look`] found of a pull request waiting to be on the default branch to merge: settled, or ready to be set to
/// merge, which [`Ready::enable`] does.
#[derive(Debug, PartialEq)]
pub enum Look {
    Settled(Landing),
    Ready(Ready),
}

/// A pull request on the default branch with the change that was reviewed, not yet set to merge. `note` says what
/// moved, and `merged_in` whether that took a merge into the session's branch, as [`Landing::Merging`] says.
#[derive(Debug, PartialEq)]
pub struct Ready {
    pub note: String,
    pub merged_in: bool,
    node_id: String,
    head: String,
    tip: String,
    since: chrono::DateTime<chrono::Utc>,
}

impl Ready {
    /// Sets it to merge, held back by a push to its head that may still be landing
    /// (`GitHubApp::enable_auto_merge_held`).
    pub async fn enable(self, app: &GitHubApp, repo: &str, pushes: &dyn PushLog) -> Landing {
        let held = app
            .enable_auto_merge_held(
                repo,
                &self.node_id,
                &[(&self.head, &self.tip)],
                &self.tip,
                pushes,
                self.since,
                MergeTarget::Pull {
                    merge_if_clean: false,
                },
            )
            .await;
        match held {
            Ok(Held::Enabled) => Landing::Merging {
                note: self.note,
                merged_in: self.merged_in,
            },
            // A push to its head may still land, or did meanwhile: it's checked again later, as it then is.
            Ok(Held::Unsettled(_)) => Landing::Waiting,
            // Not asked for (`merge_if_clean` is false), and merged either way: nothing left to do.
            Ok(Held::Merged) => Landing::Gone,
            Err(e) => Landing::Off {
                note: self.note,
                why: format!("it couldn't be set to merge ({e:#})"),
            },
        }
    }
}

/// Sets pull request `number`, opened from `payload` onto another branch, to merge once GitHub has moved it onto the
/// default branch, if its change is still the one reviewed: [`look`], then [`Ready::enable`], as the watch does with
/// what it tells kept in between.
#[cfg(test)]
pub async fn land(
    app: &GitHubApp,
    repo: &str,
    number: u64,
    payload: &Value,
    reviewed: Option<&str>,
    pushes: &dyn PushLog,
) -> Result<Landing> {
    Ok(
        match look(app, repo, number, payload, reviewed, pushes).await? {
            Look::Settled(landing) => landing,
            Look::Ready(ready) => ready.enable(app, repo, pushes).await,
        },
    )
}

/// Looks at pull request `number`, opened from `payload` onto another branch, without setting it to merge: whether
/// GitHub has moved it onto the default branch, and if so whether its change is still the one reviewed, `reviewed` being
/// the fingerprint of its diff as opened. Its old base is followed as an undecided proposal's is, so after a squash the
/// default branch is merged into its head: the one thing it writes.
pub async fn look(
    app: &GitHubApp,
    repo: &str,
    number: u64,
    payload: &Value,
    reviewed: Option<&str>,
    pushes: &dyn PushLog,
) -> Result<Look> {
    let since = pushes.mark().await.map_err(err)?;
    let pull = app.pull(repo, number).await.map_err(err)?;
    if pull["state"] != "open" {
        return Ok(Look::Settled(Landing::Gone));
    }
    if !pull["auto_merge"].is_null() {
        return Ok(Look::Settled(Landing::AutoMerging));
    }
    let default = app.default_branch(repo).await.map_err(err)?;
    if pull["base"]["ref"] != default.as_str() {
        return Ok(Look::Settled(Landing::Waiting));
    }
    let field = |key: &str| payload[key].as_str().unwrap_or_default();
    let current = pull["head"]["sha"].as_str().unwrap_or_default();
    let followed = follow_base(app, repo, field("base"), field("head"), field("head_sha")).await?;
    let (note, same_change, tip) = match followed {
        Some(followed) if followed.base == default => {
            (followed.note, followed.same_change, followed.head_sha)
        }
        // Moved onto it by hand, say, with its old base still there.
        _ => {
            let diff = app.diff_to(repo, &default, current).await.map_err(err)?;
            let same =
                reviewed.is_some() && crate::rebases::fingerprint(&diff).as_deref() == reviewed;
            (
                format!("it's now onto `{default}`"),
                same,
                current.to_owned(),
            )
        }
    };
    if !same_change {
        return Ok(Look::Settled(Landing::Off {
            note,
            why: "the change it makes isn't the one that was reviewed".into(),
        }));
    }
    Ok(Look::Ready(Ready {
        note,
        // Against the head it was opened at, not the one read now: a worker that merged into it and stopped before
        // telling leaves the merge there for the next to read, and the session has to pull it all the same.
        merged_in: tip != field("head_sha"),
        node_id: pull["node_id"].as_str().unwrap_or_default().to_owned(),
        head: field("head").to_owned(),
        tip,
        since,
    }))
}

fn edit_pull_request(payload: &Value, edits: &Value) -> Result<Value> {
    let mut payload = payload.clone();
    for field in ["title", "body"] {
        if let Some(value) = edits.get(field) {
            let text = value
                .as_str()
                .ok_or_else(|| Error::new(format!("`{field}` must be a string")))?;
            payload[field] = json!(text);
        }
    }
    if let Some(value) = edits.get("auto_merge") {
        let auto_merge = value
            .as_bool()
            .ok_or_else(|| Error::new("`auto_merge` must be true or false"))?;
        // GitHub doesn't merge a draft, so it isn't set to merge.
        payload["auto_merge"] = json!(auto_merge && payload["draft"] != true);
    }
    if payload["title"]
        .as_str()
        .is_none_or(|title| title.trim().is_empty())
    {
        return Err(Error::new("a title is required"));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_pull_requests() {
        let payload = json!({"repo": "a/one", "title": "Old", "body": "Old body"});
        let edited = edit_pull_request(&payload, &json!({"title": "New"})).unwrap();
        assert_eq!(edited["title"], "New");
        assert_eq!(edited["body"], "Old body");
        assert!(edit_pull_request(&payload, &json!({"title": " "})).is_err());
        assert!(edit_pull_request(&payload, &json!({"body": 1})).is_err());
        assert_eq!(
            edit_pull_request(&payload, &json!({"auto_merge": true})).unwrap()["auto_merge"],
            true
        );
        assert!(edit_pull_request(&payload, &json!({"auto_merge": "yes"})).is_err());
        let draft = json!({"repo": "a/one", "title": "Old", "draft": true});
        assert_eq!(
            edit_pull_request(&draft, &json!({"auto_merge": true})).unwrap()["auto_merge"],
            false
        );
    }

    #[test]
    fn reviews_a_stack_as_a_whole() {
        let payload = json!({"repo": "a/one", "base": "main", "pull_requests": [
            {"head": "s-1", "base": "main", "head_sha": "111", "title": "One", "body": "First."},
            {"head": "s-2", "base": "s-1", "head_sha": "222", "title": "Two", "body": "Second."},
        ]});
        let subject = stack_review_subject(&payload).unwrap();
        assert_eq!(
            (
                subject.base.as_str(),
                subject.head.as_str(),
                subject.head_sha.as_str()
            ),
            ("main", "s-2", "222")
        );
        assert_eq!(subject.title, "a stack of 2 pull requests");
        assert!(
            subject
                .body
                .contains("## 2. Two (`s-2` into `s-1`)\n\nSecond.")
        );
    }

    #[test]
    fn a_followed_stack_keeps_its_review_only_at_the_commits_compared() {
        let proposed = json!({"pull_requests": [{"head_sha": "b1"}, {"head_sha": "c1"}]});
        // The bottom merged its new base in, at m1, and nothing else moved.
        let prepared = json!({"pull_requests": [{"head_sha": "m1"}, {"head_sha": "c1"}]});
        assert!(pins_held(&proposed, &prepared, "m1"));
        // A push to the bottom after it was compared, or to a layer above.
        assert!(!pins_held(&proposed, &prepared, "b1"));
        let pushed = json!({"pull_requests": [{"head_sha": "m1"}, {"head_sha": "c2"}]});
        assert!(!pins_held(&proposed, &pushed, "m1"));
    }

    #[test]
    fn edits_stacks_by_position() {
        let payload = json!({"repo": "a/one", "pull_requests": [
            {"head": "s-1", "title": "One", "body": "1"},
            {"head": "s-2", "title": "Two", "body": "2"},
        ]});
        let edited = edit_stack(
            &payload,
            &json!({"pull_requests": [{}, {"title": "Second"}]}),
        )
        .unwrap();
        assert_eq!(edited["pull_requests"][0]["title"], "One");
        assert_eq!(edited["pull_requests"][1]["title"], "Second");
        assert_eq!(edited["pull_requests"][1]["body"], "2");
        assert_eq!(edit_stack(&payload, &json!({})).unwrap(), payload);
        assert!(edit_stack(&payload, &json!({"pull_requests": [{}, {}, {}]})).is_err());
        assert!(edit_stack(&payload, &json!({"pull_requests": [{"title": ""}]})).is_err());
        assert_eq!(
            edit_stack(&payload, &json!({"auto_merge": true})).unwrap()["auto_merge"],
            true
        );
        assert!(edit_stack(&payload, &json!({"auto_merge": "yes"})).is_err());
        let mut drafted = payload.clone();
        drafted["pull_requests"][1]["draft"] = json!(true);
        assert_eq!(
            edit_stack(&drafted, &json!({"auto_merge": true})).unwrap()["auto_merge"],
            false
        );
    }

    /// Pinning a stack's layers where they are, from a fake GitHub where `main` is at `c0`, `a` at `a1` and `b`, the
    /// layer above it, at `b1`.
    mod pinning {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        use axum::extract::{Path, State};
        use axum::http::HeaderMap;
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;
        use axum::{Json, Router};

        use super::*;

        struct Fake {
            branches: HashMap<&'static str, &'static str>,
            /// What GitHub answers for a comparison, by its range: `ahead_by` for `onto...head`, `status` for
            /// `sha...sha`, which asks whether the second has the first.
            compared: HashMap<&'static str, Value>,
            /// The ranges compared as JSON, in order.
            asked: Mutex<Vec<String>>,
        }

        type Shared = State<Arc<Fake>>;

        async fn commit(
            State(fake): Shared,
            Path((_, _, name)): Path<(String, String, String)>,
        ) -> Json<Value> {
            Json(json!({"sha": fake.branches[name.as_str()]}))
        }

        async fn compare(
            State(fake): Shared,
            Path((_, _, range)): Path<(String, String, String)>,
            headers: HeaderMap,
        ) -> Response {
            if headers["accept"] == "application/vnd.github.diff" {
                return "diff --git a/f b/f\n+f\n".into_response();
            }
            fake.asked.lock().unwrap().push(range.clone());
            Json(fake.compared[range.as_str()].clone()).into_response()
        }

        /// GitHub where `b` has one commit on `a`, `b_on_a` says whether it has `a`'s latest commit, and `a` has
        /// one on `main`.
        async fn pin(
            b_ahead: u64,
            b_on_a: &str,
        ) -> (Arc<Fake>, std::result::Result<Vec<String>, Unpinned>) {
            let fake = Arc::new(Fake {
                branches: HashMap::from([("main", "c0"), ("a", "a1"), ("b", "b1")]),
                compared: HashMap::from([
                    ("main...a", json!({"ahead_by": 1})),
                    ("a...b", json!({"ahead_by": b_ahead})),
                    ("a1...b1", json!({"status": b_on_a})),
                ]),
                asked: Mutex::default(),
            });
            let router = Router::new()
                .route("/repos/{owner}/{name}/commits/{*reference}", get(commit))
                .route("/repos/{owner}/{name}/compare/{*range}", get(compare))
                .with_state(fake.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await });
            let app = GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap();
            let app = Acting::GitHub(Arc::new(app));
            let pinned = pin_layers(&app, "o/r", "main", &["a".into(), "b".into()])
                .await
                .unwrap();
            (fake, pinned)
        }

        #[tokio::test]
        async fn each_layer_is_compared_once() {
            let (fake, pinned) = pin(1, "ahead").await;
            assert_eq!(pinned, Ok(vec!["a1".to_owned(), "b1".to_owned()]));
            assert_eq!(
                *fake.asked.lock().unwrap(),
                ["main...a", "a...b", "a1...b1"]
            );
        }

        #[tokio::test]
        async fn an_empty_layer_is_held_for_its_author() {
            let (fake, pinned) = pin(0, "ahead").await;
            let unpinned = pinned.unwrap_err();
            assert_eq!(
                unpinned,
                Unpinned::Empty {
                    head: "b".into(),
                    onto: "a".into()
                }
            );
            assert_eq!(*fake.asked.lock().unwrap(), ["main...a", "a...b"]);
            assert!(unpinned.held(false).starts_with(
                "`b` has no commits that aren't on `a` any more, so it has nothing to add"
            ));
        }

        #[tokio::test]
        async fn a_layer_out_of_step_is_held_for_its_author() {
            let (fake, pinned) = pin(1, "diverged").await;
            let Err(Unpinned::Unstacked(why)) = pinned else {
                panic!("pinned out of step: {pinned:?}");
            };
            assert!(
                why.starts_with("`b` doesn't have the latest commit of `a`"),
                "{why}"
            );
            assert_eq!(
                *fake.asked.lock().unwrap(),
                ["main...a", "a...b", "a1...b1"]
            );
        }
    }

    /// A fake GitHub where `sloppod/a-one` merged into `main` as #7, at `a1`, and is gone, and `sloppod/a-two`, at
    /// `b1`, builds on it: proposed with `sloppod/a-one` as its base.
    mod merged_base {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        use axum::extract::{Path, Query, State};
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::{IntoResponse, Response};
        use axum::routing::{get, post};
        use axum::{Json, Router};

        use super::*;
        use crate::github::LocalPushes;

        const ONE: &str = "diff --git a/one b/one\n+one\n";
        const TWO: &str = "diff --git a/two b/two\n+two\n";

        #[derive(Default)]
        struct Fake {
            branches: Mutex<HashMap<String, String>>,
            merged: Vec<Value>,
            /// Commits in `main`'s history.
            in_main: Vec<&'static str>,
            /// Diffs by `base...sha`.
            diffs: HashMap<String, String>,
            conflicts: bool,
            writes: Mutex<Vec<String>>,
            /// The open pull request from `sloppod/a-two`, #8, by its number.
            open: Value,
        }

        type Shared = State<Arc<Fake>>;

        async fn branch(
            State(fake): Shared,
            Path((_, _, name)): Path<(String, String, String)>,
        ) -> Response {
            match fake.branches.lock().unwrap().get(&name) {
                Some(sha) => Json(json!({"name": name, "commit": {"sha": sha}})).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }

        async fn commit(
            State(fake): Shared,
            Path((_, _, name)): Path<(String, String, String)>,
        ) -> Json<Value> {
            let sha = fake
                .branches
                .lock()
                .unwrap()
                .get(&name)
                .cloned()
                .unwrap_or(name);
            Json(json!({"sha": sha}))
        }

        async fn pulls(
            State(fake): Shared,
            Query(query): Query<HashMap<String, String>>,
        ) -> Json<Value> {
            let head = query["head"].split_once(':').unwrap().1.to_owned();
            assert_eq!(query["state"], "closed");
            Json(json!(
                fake.merged
                    .iter()
                    .filter(|p| p["head"]["ref"] == head.as_str())
                    .collect::<Vec<_>>()
            ))
        }

        async fn compare(
            State(fake): Shared,
            Path((_, _, range)): Path<(String, String, String)>,
            headers: HeaderMap,
        ) -> Response {
            if headers["accept"] == "application/vnd.github.diff" {
                let tip = |name: &str| {
                    fake.branches
                        .lock()
                        .unwrap()
                        .get(name)
                        .cloned()
                        .unwrap_or(name.into())
                };
                let (base, sha) = range.split_once("...").unwrap();
                // Named by branch or by commit alike.
                let key = format!("{base}...{}", tip(sha));
                return fake
                    .diffs
                    .get(&key)
                    .cloned()
                    .unwrap_or_default()
                    .into_response();
            }
            let (sha, reference) = range.split_once("...").unwrap();
            assert_eq!(reference, "main");
            let status = if fake.in_main.contains(&sha) {
                "ahead"
            } else {
                "diverged"
            };
            Json(json!({"status": status})).into_response()
        }

        async fn merge(State(fake): Shared, Json(body): Json<Value>) -> Response {
            let (into, from) = (
                body["base"].as_str().unwrap(),
                body["head"].as_str().unwrap(),
            );
            fake.writes
                .lock()
                .unwrap()
                .push(format!("merge {from} into {into}"));
            if fake.conflicts {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"message": "Merge conflict"})),
                )
                    .into_response();
            }
            fake.branches
                .lock()
                .unwrap()
                .insert(into.to_owned(), "m1".into());
            (StatusCode::CREATED, Json(json!({"sha": "m1"}))).into_response()
        }

        async fn repository() -> Json<Value> {
            Json(json!({"default_branch": "main", "allow_rebase_merge": true}))
        }

        async fn open(State(fake): Shared) -> Json<Value> {
            Json(fake.open.clone())
        }

        async fn graphql(State(fake): Shared, Json(body): Json<Value>) -> Json<Value> {
            assert!(
                body["query"]
                    .as_str()
                    .unwrap()
                    .contains("enablePullRequestAutoMerge")
            );
            fake.writes.lock().unwrap().push(format!(
                "auto-merge {}",
                body["variables"]["head"].as_str().unwrap()
            ));
            Json(json!({"data": {}}))
        }

        fn fake(squashed: bool) -> Fake {
            let mut fake = Fake {
                merged: vec![json!({
                    "number": 7, "merged_at": "2026-11-03T08:00:00Z",
                    "head": {"ref": "sloppod/a-one", "sha": "a1"}, "base": {"ref": "main"},
                })],
                in_main: if squashed { vec![] } else { vec!["a1"] },
                ..Fake::default()
            };
            fake.branches.lock().unwrap().extend([
                ("main".to_owned(), "c1".to_owned()),
                ("sloppod/a-two".to_owned(), "b1".to_owned()),
            ]);
            // The change as proposed, and as it compares with `main` afterwards: a squash leaves `sloppod/a-one`'s
            // change in it until `main` is merged in.
            fake.diffs.insert("a1...b1".into(), TWO.into());
            let after = if squashed {
                format!("{ONE}{TWO}")
            } else {
                TWO.into()
            };
            fake.diffs.insert("main...b1".into(), after);
            fake.diffs.insert("main...m1".into(), TWO.into());
            fake
        }

        async fn github(fake: Fake) -> (Arc<Fake>, GitHubApp) {
            let fake = Arc::new(fake);
            let router = Router::new()
                .route("/repos/{owner}/{name}/branches/{*branch}", get(branch))
                .route("/repos/{owner}/{name}/commits/{*reference}", get(commit))
                .route("/repos/{owner}/{name}/pulls", get(pulls))
                .route("/repos/{owner}/{name}/compare/{*range}", get(compare))
                .route("/repos/{owner}/{name}/merges", post(merge))
                .route("/repos/{owner}/{name}", get(repository))
                .route("/repos/{owner}/{name}/pulls/{number}", get(open))
                .route("/graphql", post(graphql))
                .with_state(fake.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await });
            (
                fake,
                GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap(),
            )
        }

        async fn follow(app: &GitHubApp) -> Option<FollowedBase> {
            follow_base(app, "o/r", "sloppod/a-one", "sloppod/a-two", "b1")
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn a_merge_commit_leaves_the_branch_as_it_is() {
            let (fake, app) = github(fake(false)).await;
            let followed = follow(&app).await.unwrap();
            assert_eq!(followed.base, "main");
            assert!(followed.same_change);
            assert_eq!(followed.conflict, None);
            assert_eq!(followed.head_sha, "b1");
            assert!(
                followed
                    .note
                    .contains("`sloppod/a-one` merged into `main` (#7)"),
                "{}",
                followed.note
            );
            assert!(fake.writes.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_squash_is_left_out_by_merging_the_new_base_in() {
            let (fake, app) = github(fake(true)).await;
            let followed = follow(&app).await.unwrap();
            assert_eq!(followed.base, "main");
            // What's left is the change that was proposed.
            assert!(followed.same_change);
            assert_eq!(followed.conflict, None);
            assert_eq!(followed.head_sha, "m1");
            assert!(
                followed
                    .note
                    .contains("merged `main` into `sloppod/a-two` (now at m1)"),
                "{}",
                followed.note
            );
            assert_eq!(
                *fake.writes.lock().unwrap(),
                ["merge main into sloppod/a-two"]
            );
        }

        #[tokio::test]
        async fn a_conflict_moves_it_and_leaves_the_merge_to_the_author() {
            let (_, app) = github(Fake {
                conflicts: true,
                ..fake(true)
            })
            .await;
            let followed = follow(&app).await.unwrap();
            assert_eq!(followed.base, "main");
            // It carries `sloppod/a-one`'s change too now, which wasn't reviewed with it.
            assert!(!followed.same_change);
            assert!(
                followed
                    .note
                    .contains("merge `main` into `sloppod/a-two` yourself"),
                "{}",
                followed.note
            );
            // An undecided proposal is withdrawn for it (#535).
            assert_eq!(
                followed.conflict.as_deref(),
                Some("`sloppod/a-two` conflicts with `main`")
            );
        }

        #[tokio::test]
        async fn a_stack_that_merged_from_the_bottom_up_is_followed_to_the_end() {
            let mut below = fake(false);
            // `sloppod/a-one` merged into `sloppod/a-zero`, which then merged into `main`; both are gone.
            below.merged = vec![
                json!({"number": 7, "merged_at": "2026-11-03T08:00:00Z",
                       "head": {"ref": "sloppod/a-one", "sha": "a1"}, "base": {"ref": "sloppod/a-zero"}}),
                json!({"number": 6, "merged_at": "2026-11-03T08:01:00Z",
                       "head": {"ref": "sloppod/a-zero", "sha": "a1"}, "base": {"ref": "main"}}),
            ];
            let (_, app) = github(below).await;
            let followed = follow(&app).await.unwrap();
            assert_eq!(followed.base, "main");
            assert!(followed.note.contains("(#7, #6)"), "{}", followed.note);
        }

        #[tokio::test]
        async fn a_base_that_is_there_or_went_unmerged_is_left_alone() {
            let there = fake(false);
            there
                .branches
                .lock()
                .unwrap()
                .insert("sloppod/a-one".into(), "a1".into());
            let (seen, app) = github(there).await;
            assert!(follow(&app).await.is_none());
            assert!(seen.writes.lock().unwrap().is_empty());

            let (_, app) = github(Fake {
                merged: vec![],
                ..fake(false)
            })
            .await;
            assert!(follow(&app).await.is_none());
        }

        /// #8, from `sloppod/a-two` at `b1`, opened onto `sloppod/a-one` and now onto `base`.
        fn opened(base: &str) -> Value {
            json!({"state": "open", "node_id": "PR8", "auto_merge": null,
                   "base": {"ref": base}, "head": {"ref": "sloppod/a-two", "sha": "b1"}})
        }

        async fn landing(fake: Fake) -> (Arc<Fake>, Landing) {
            landing_after(fake, &LocalPushes::default()).await
        }

        async fn landing_after(fake: Fake, pushes: &dyn PushLog) -> (Arc<Fake>, Landing) {
            let payload = json!({"repo": "o/r", "base": "sloppod/a-one", "head": "sloppod/a-two", "head_sha": "b1"});
            let reviewed = crate::rebases::fingerprint(TWO).unwrap();
            let (fake, app) = github(fake).await;
            let landing = land(&app, "o/r", 8, &payload, Some(&reviewed), pushes)
                .await
                .unwrap();
            (fake, landing)
        }

        #[tokio::test]
        async fn a_pull_request_onto_another_branch_waits_until_it_is_on_the_default_branch() {
            let (seen, landed) = landing(Fake {
                open: opened("sloppod/a-one"),
                ..fake(false)
            })
            .await;
            assert_eq!(landed, Landing::Waiting);
            assert!(seen.writes.lock().unwrap().is_empty());

            let mut closed = opened("main");
            closed["state"] = json!("closed");
            let (seen, landed) = landing(Fake {
                open: closed,
                ..fake(false)
            })
            .await;
            assert_eq!(landed, Landing::Gone);
            assert!(seen.writes.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn on_the_default_branch_it_is_set_to_merge_at_its_head() {
            let (seen, landed) = landing(Fake {
                open: opened("main"),
                ..fake(false)
            })
            .await;
            assert!(
                matches!(
                    landed,
                    Landing::Merging {
                        merged_in: false,
                        ..
                    }
                ),
                "{landed:?}"
            );
            assert_eq!(*seen.writes.lock().unwrap(), ["auto-merge b1"]);
        }

        #[tokio::test]
        async fn after_a_squash_it_is_set_to_merge_once_the_default_branch_is_merged_in() {
            let (seen, landed) = landing(Fake {
                open: opened("main"),
                ..fake(true)
            })
            .await;
            assert!(
                matches!(
                    landed,
                    Landing::Merging {
                        merged_in: true,
                        ..
                    }
                ),
                "{landed:?}"
            );
            assert_eq!(
                *seen.writes.lock().unwrap(),
                ["merge main into sloppod/a-two", "auto-merge m1"]
            );
        }

        #[tokio::test]
        async fn a_change_that_is_not_the_one_reviewed_is_not_set_to_merge() {
            let (seen, landed) = landing(Fake {
                open: opened("main"),
                conflicts: true,
                ..fake(true)
            })
            .await;
            assert!(matches!(landed, Landing::Off { .. }), "{landed:?}");
            assert_eq!(
                *seen.writes.lock().unwrap(),
                ["merge main into sloppod/a-two"]
            );

            // Moved onto the default branch by hand, with its old base still there and its change on top.
            let by_hand = Fake {
                open: opened("main"),
                ..fake(true)
            };
            by_hand
                .branches
                .lock()
                .unwrap()
                .insert("sloppod/a-one".into(), "a1".into());
            let (seen, landed) = landing(by_hand).await;
            assert!(matches!(landed, Landing::Off { .. }), "{landed:?}");
            assert!(seen.writes.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_push_that_may_still_land_holds_it_back() {
            let pushes = LocalPushes::default();
            // Sent from `b1` before the check, with auto-merge off, so the guard had nothing to turn off.
            pushes.admit("o/r", "sloppod/a-two", "b1").await.unwrap();
            let (seen, landed) = landing_after(
                Fake {
                    open: opened("main"),
                    ..fake(false)
                },
                &pushes,
            )
            .await;
            assert_eq!(landed, Landing::Waiting);
            assert!(seen.writes.lock().unwrap().is_empty());
        }
    }
}
