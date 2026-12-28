//! Whoever a proposal acts as on a repository, on the forge the repository is on (ADR 40): GitHub, or a Forgejo. What
//! both forges do is done here for either, in the shape GitHub's client gives, so a kind reads its answers the same
//! way whichever forge it's on; what only GitHub does is refused on a Forgejo, with the reason, when it's proposed.

use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sloppod_contracts::forge::{
    Forge, IssueChange, NewPull, Pull, PullChange, PullState, forge_of, is_hosted,
};
use sloppod_contracts::{Error, Result, SessionContext};
use sloppod_forgejo::Forgejo;

use crate::credentials::Credentials;
use crate::github::GitHubApp;

/// The client a proposal reads and acts with on a repository.
#[derive(Clone)]
pub enum Acting {
    GitHub(Arc<GitHubApp>),
    Forgejo(Arc<Forgejo>),
}

/// The client a proposal acts with on `repo` (ADR 29, ADR 40): on GitHub, the identity the session's grant of `repo`
/// names, or the GitHub App; on a Forgejo, the token the grant names, which has to be for that Forgejo.
pub async fn acting_for(
    credentials: &Credentials,
    session: &SessionContext,
    repo: &str,
) -> Result<Acting> {
    if !is_hosted(repo) {
        return super::github_for(credentials, session, repo)
            .await
            .map(Acting::GitHub);
    }
    let credential = session.repo_credential(repo);
    crate::github::record_credential(credential);
    credentials
        .forgejo_for(&session.owner, repo, credential)
        .await
        .map(Acting::Forgejo)
        .map_err(|e| Error::new(format!("{e:#}")))
}

/// Why `what`, which only GitHub has, isn't done on `repo`, which is on a Forgejo: `instead` says what to do.
pub fn github_only(repo: &str, what: &str, instead: &str) -> Error {
    Error::new(format!(
        "{repo} is on a {}, which has no {what}, so sloppod can't propose that there; {instead}",
        forge_of(repo)
    ))
}

/// A pull request as GitHub's client gives one, from a forge's: what a kind's result and payload carry.
pub fn pull_json(pull: &Pull) -> Value {
    json!({
        "number": pull.number,
        "url": pull.url,
        "html_url": pull.url,
        "title": pull.title,
        "body": pull.body,
        "draft": pull.draft,
        "state": if pull.state == PullState::Open { "open" } else { "closed" },
        "merged": pull.state == PullState::Merged,
        "user": {"login": pull.author},
        "base": {"ref": pull.base},
        "head": {
            "ref": pull.head,
            "sha": pull.head_sha,
            "repo": pull.head_repo.as_ref().map(|repo| json!({"full_name": repo})),
        },
    })
}

impl Acting {
    /// What both forges read alike.
    pub fn forge(&self) -> &dyn Forge {
        match self {
            Acting::GitHub(app) => app.as_ref(),
            Acting::Forgejo(forgejo) => forgejo.as_ref(),
        }
    }

    /// GitHub's client, for what only GitHub does; on a Forgejo, the refusal `github_only` gives.
    pub fn github(&self, repo: &str, what: &str, instead: &str) -> Result<&Arc<GitHubApp>> {
        match self {
            Acting::GitHub(app) => Ok(app),
            Acting::Forgejo(_) => Err(github_only(repo, what, instead)),
        }
    }

    pub fn is_github(&self) -> bool {
        matches!(self, Acting::GitHub(_))
    }

    /// The diff from `base` to the commit `sha`, as of their merge base.
    pub async fn diff_to(&self, repo: &str, base: &str, sha: &str) -> anyhow::Result<String> {
        match self {
            Acting::GitHub(app) => app.diff_to(repo, base, sha).await,
            Acting::Forgejo(forgejo) => forgejo.diff_to(repo, base, sha).await,
        }
    }

    /// The files that conflict when `base` is merged into the commit `head`.
    pub async fn conflicts(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Vec<String>> {
        match self {
            Acting::GitHub(app) => app.conflicts(repo, base, head).await,
            Acting::Forgejo(forgejo) => forgejo.conflicts(repo, base, head).await,
        }
    }

    /// Pull request `number`, in GitHub's shape ([`pull_json`] on a Forgejo); an error for an issue that isn't one.
    pub async fn pull(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        match self {
            Acting::GitHub(app) => app.pull(repo, number).await,
            Acting::Forgejo(forgejo) => Ok(pull_json(&forgejo.pull(repo, number).await?)),
        }
    }

    /// The open pull request from `head` onto `base`, if there is one, as [`Acting::create_pull`] gives one.
    pub async fn open_pull(
        &self,
        repo: &str,
        head: &str,
        base: &str,
    ) -> anyhow::Result<Option<Value>> {
        match self {
            Acting::GitHub(app) => app.open_pull(repo, head, base).await,
            Acting::Forgejo(forgejo) => Ok(forgejo
                .open_pulls_from(repo, head)
                .await?
                .iter()
                .find(|pull| pull.base == base)
                .map(pull_json)),
        }
    }

    /// Opens a pull request from `{title, body, head, base, draft}`; gives its `url` and `number` (and on GitHub its
    /// `node_id`).
    pub async fn create_pull(&self, repo: &str, request: &Value) -> anyhow::Result<Value> {
        match self {
            Acting::GitHub(app) => app.create_pull(repo, request).await,
            Acting::Forgejo(forgejo) => {
                let text = |key: &str| request[key].as_str().unwrap_or_default().to_owned();
                let pull = NewPull {
                    title: text("title"),
                    body: text("body"),
                    base: text("base"),
                    head: text("head"),
                    draft: request["draft"].as_bool().unwrap_or(false),
                };
                Ok(pull_json(&forgejo.create_pull(repo, &pull).await?))
            }
        }
    }

    /// An issue's `title` and `body`.
    pub async fn issue(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        match self {
            Acting::GitHub(app) => app.issue(repo, number).await,
            Acting::Forgejo(forgejo) => {
                let issue = forgejo.issue(repo, number).await?;
                Ok(json!({"title": issue.title, "body": issue.body}))
            }
        }
    }

    /// Issues, not pull requests, updated since `since`, each as `{url, number, body}`.
    pub async fn issues_since(
        &self,
        repo: &str,
        since: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Value>> {
        match self {
            Acting::GitHub(app) => app.issues_since(repo, since).await,
            Acting::Forgejo(forgejo) => Ok(forgejo
                .issues_since(repo, since)
                .await?
                .iter()
                .map(|issue| json!({"url": issue.url, "number": issue.number, "body": issue.body}))
                .collect()),
        }
    }

    /// Makes the labels named that the repository doesn't have yet, for [`Acting::create_issue`]. A Forgejo's client
    /// makes them as it files an issue.
    pub async fn ensure_labels(&self, repo: &str, names: &[&str]) -> anyhow::Result<()> {
        match self {
            Acting::GitHub(app) => app.ensure_labels(repo, names).await,
            Acting::Forgejo(_) => Ok(()),
        }
    }

    /// Files an issue from `{title, body, labels}`; gives its `url` and `number`.
    pub async fn create_issue(&self, repo: &str, issue: &Value) -> anyhow::Result<Value> {
        match self {
            Acting::GitHub(app) => app.create_issue(repo, issue).await,
            Acting::Forgejo(forgejo) => {
                let labels: Vec<String> = issue["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|label| label.as_str().map(str::to_owned))
                    .collect();
                let filed = forgejo
                    .create_issue(
                        repo,
                        issue["title"].as_str().unwrap_or_default(),
                        issue["body"].as_str().unwrap_or_default(),
                        &labels,
                    )
                    .await?;
                let mut result = json!({"url": filed.url, "number": filed.number});
                // Left out without a word where the token's account can't write to the repository.
                let missing: Vec<&String> = labels
                    .iter()
                    .filter(|wanted| !filed.labels.iter().any(|l| l.eq_ignore_ascii_case(wanted)))
                    .collect();
                if !missing.is_empty() {
                    result["unlabelled"] = json!(missing);
                }
                Ok(result)
            }
        }
    }

    pub async fn comment(&self, repo: &str, number: u64, body: &str) -> anyhow::Result<()> {
        match self {
            Acting::GitHub(app) => app.comment_on_issue(repo, number, body).await,
            Acting::Forgejo(forgejo) => Ok(forgejo.comment(repo, number, body).await?),
        }
    }

    /// The bodies of an issue's or pull request's comments.
    pub async fn comments(&self, repo: &str, number: u64) -> anyhow::Result<Vec<String>> {
        match self {
            Acting::GitHub(app) => app.issue_comments(repo, number).await,
            Acting::Forgejo(forgejo) => Ok(forgejo.comments(repo, number).await?),
        }
    }

    /// Adds labels to an issue or pull request, making those the repository doesn't have, and takes others off.
    pub async fn relabel(
        &self,
        repo: &str,
        number: u64,
        add: &[&str],
        remove: &[&str],
    ) -> anyhow::Result<()> {
        match self {
            Acting::GitHub(app) => {
                if !add.is_empty() {
                    app.ensure_labels(repo, add).await?;
                    app.add_labels(repo, number, add).await?;
                }
                for label in remove {
                    app.remove_label(repo, number, label).await?;
                }
                Ok(())
            }
            Acting::Forgejo(forgejo) => {
                let change = IssueChange {
                    add_labels: add.iter().map(|l| (*l).to_owned()).collect(),
                    remove_labels: remove.iter().map(|l| (*l).to_owned()).collect(),
                    ..IssueChange::default()
                };
                Ok(forgejo.update_issue(repo, number, &change).await?)
            }
        }
    }

    /// Changes an issue's `title`, `body` and `state` (`state_reason` too, on GitHub).
    pub async fn update_issue(&self, repo: &str, number: u64, patch: &Value) -> anyhow::Result<()> {
        match self {
            Acting::GitHub(app) => app.update_issue(repo, number, patch).await,
            Acting::Forgejo(forgejo) => {
                let text = |key: &str| patch[key].as_str().map(str::to_owned);
                let change = IssueChange {
                    title: text("title"),
                    body: text("body"),
                    open: patch["state"].as_str().map(|state| state == "open"),
                    ..IssueChange::default()
                };
                Ok(forgejo.update_issue(repo, number, &change).await?)
            }
        }
    }

    /// Changes a pull request: on a Forgejo through its own API, which keeps a draft's title one when it's retitled.
    /// `pull` is the pull request as read ([`Acting::pull`]).
    pub async fn update_pull(
        &self,
        repo: &str,
        pull: &Value,
        change: &PullChange,
    ) -> anyhow::Result<()> {
        let number = pull["number"]
            .as_u64()
            .context("a pull request without its number")?;
        match self {
            Acting::GitHub(app) => {
                if change.open == Some(true) {
                    app.update_issue(repo, number, &json!({"state": "open"}))
                        .await?;
                }
                if change.ready && pull["draft"] == true {
                    app.mark_ready(repo, pull["node_id"].as_str().unwrap_or_default())
                        .await?;
                }
                let mut patch = serde_json::Map::new();
                if let Some(title) = &change.title {
                    patch.insert("title".into(), json!(title));
                }
                if let Some(body) = &change.body {
                    patch.insert("body".into(), json!(body));
                }
                if change.open == Some(false) {
                    patch.insert("state".into(), json!("closed"));
                }
                if !patch.is_empty() {
                    app.update_issue(repo, number, &Value::Object(patch))
                        .await?;
                }
                Ok(())
            }
            Acting::Forgejo(forgejo) => {
                let change = PullChange {
                    ready: change.ready && pull["draft"] == true,
                    ..change.clone()
                };
                Ok(forgejo.update_pull(repo, number, &change).await?)
            }
        }
    }
}
