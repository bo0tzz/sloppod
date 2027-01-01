//! Pull requests: reading, following, opening, changing and merging them.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, bail};
use futures::{StreamExt, TryStreamExt};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sloppod_contracts::forge::{
    Check, CheckState, NewPull, Pull, PullChange, PullState, PullStatus, Review, ReviewState,
};
use sloppod_contracts::same_repo;
use sloppod_github::without_agent_credits;

use crate::Forgejo;
use crate::http::{AT_ONCE, AUTHZ_TIMEOUT, Ask, plain};

/// The most pages of open pull requests looked through for a branch's.
const MAX_PULL_PAGES: usize = 40;
const MAX_STATUS_PAGES: usize = 20;
/// Cancelling a branch's scheduled merges, all in all: the authorizer does it while it decides a push, which Envoy
/// gives it 10 s for, and must have an answer to refuse with.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(8);

/// What makes a title a draft's on a Forgejo whose administrator hasn't said otherwise, whatever the case.
const DRAFT_PREFIXES: [&str; 2] = ["WIP:", "[WIP]"];

/// A title without the prefixes that make it a draft's.
fn undrafted(title: &str) -> &str {
    let mut title = title.trim();
    while let Some(rest) = DRAFT_PREFIXES.iter().find_map(|prefix| {
        let start = title.get(..prefix.len())?;
        start
            .eq_ignore_ascii_case(prefix)
            .then(|| title[prefix.len()..].trim_start())
    }) {
        title = rest;
    }
    title
}

/// The title that a pull request called `title` has there, a draft or not: only `draft` says which.
fn titled(title: &str, draft: bool) -> anyhow::Result<String> {
    let title = undrafted(title);
    if title.is_empty() {
        bail!("a pull request needs a title");
    }
    Ok(if draft {
        format!("{} {title}", DRAFT_PREFIXES[0])
    } else {
        title.to_owned()
    })
}

/// A pull request opened by a push to `refs/for/`, whose head is a name its author made up and not a branch.
pub(crate) fn has_no_branch(pull: &Value) -> bool {
    pull["flow"].as_u64() == Some(1)
}

fn open_state(open: bool) -> &'static str {
    if open { "open" } else { "closed" }
}

impl Forgejo {
    /// A pull request as the API has it. A draft's title is given without its prefix, which `draft` stands for.
    fn read_pull(&self, repo: &str, pull: &Value) -> anyhow::Result<Pull> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let number = pull["number"]
            .as_u64()
            .with_context(|| format!("{} gave a pull request it couldn't read", self.host))?;
        let draft = pull["draft"].as_bool() == Some(true);
        let title = text(&pull["title"]);
        let (base, head) = (&pull["base"], &pull["head"]);
        Ok(Pull {
            number,
            url: self.repo_name(repo)?.pull_url(number),
            title: if draft {
                undrafted(&title).to_owned()
            } else {
                title
            },
            body: text(&pull["body"]),
            state: if pull["merged"].as_bool() == Some(true) {
                PullState::Merged
            } else if pull["state"] == "open" {
                PullState::Open
            } else {
                PullState::Closed
            },
            draft,
            author: text(&pull["user"]["login"]),
            base: text(&base["ref"]),
            // `ref` is the pull request's own once the branch is gone.
            head: text(&head["label"]),
            head_repo: head["repo"]["full_name"]
                .as_str()
                .filter(|_| !has_no_branch(pull))
                .map(|name| format!("{}/{name}", self.host)),
            head_sha: text(&head["sha"]),
        })
    }

    async fn raw_pull(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        let path = self.repo_path(repo, &format!("/pulls/{number}"))?;
        self.get_json(&path, &[]).await
    }

    pub async fn pull(&self, repo: &str, number: u64) -> sloppod_contracts::Result<Pull> {
        self.raw_pull(repo, number)
            .await
            .and_then(|pull| self.read_pull(repo, &pull))
            .map_err(crate::err)
    }

    /// The open pull requests whose head is `branch` of `repo` itself, not a fork's of the same name. All of them, or
    /// an error: whoever guards a push to `branch` relies on none being left out.
    pub async fn open_pulls_from(
        &self,
        repo: &str,
        branch: &str,
    ) -> sloppod_contracts::Result<Vec<Pull>> {
        self.pulls_from(repo, branch).await.map_err(crate::err)
    }

    async fn pulls_from(&self, repo: &str, branch: &str) -> anyhow::Result<Vec<Pull>> {
        let path = self.repo_path(repo, "/pulls")?;
        // 17 lists only those from a branch called this, in forks too; 15 doesn't know `head` and lists them all.
        // The oldest first, so one opened meanwhile doesn't move another to a page that was read already.
        let query = [("state", "open"), ("head", branch), ("sort", "oldest")];
        let list = self.whole_list(&path, &query, MAX_PULL_PAGES).await?;
        let mut pulls = BTreeMap::new();
        for pull in &list {
            // One it fails to read is null in the list, and may be from this branch.
            let pull = self.read_pull(repo, pull)?;
            let from_here = pull
                .head_repo
                .as_deref()
                .is_some_and(|r| same_repo(r, repo));
            if pull.state == PullState::Open && from_here && pull.head == branch {
                pulls.insert(pull.number, pull);
            }
        }
        Ok(pulls.into_values().collect())
    }

    /// The base of the open pull request from `branch`: `pull`'s if it's still open from there, otherwise any's.
    pub(crate) async fn base_of_open_pull(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> anyhow::Result<Option<String>> {
        let pulls = self.pulls_from(repo, branch).await?;
        let named = pulls.iter().find(|p| Some(p.number) == pull);
        Ok(named.or(pulls.first()).map(|pull| pull.base.clone()))
    }

    /// Its checks, reviews and whether it merges, in one reading. Checks are the head's commit statuses, which
    /// Forgejo's own CI reports too, the newest of each context. Of the reviews, those still being written or dismissed
    /// are left out, and approvals of an earlier commit. `mergeable` is false only once the files that conflict are
    /// known: the Forgejo says no as well while it's still checking, and for a draft.
    pub async fn pull_status(
        &self,
        repo: &str,
        number: u64,
    ) -> sloppod_contracts::Result<PullStatus> {
        self.status_of(repo, number).await.map_err(crate::err)
    }

    async fn status_of(&self, repo: &str, number: u64) -> anyhow::Result<PullStatus> {
        let raw = self.raw_pull(repo, number).await?;
        let pull = self.read_pull(repo, &raw)?;
        let mergeable = async {
            if raw["mergeable"].as_bool() == Some(true) {
                return Some(true);
            }
            if pull.state != PullState::Open || pull.head_sha.is_empty() {
                return None;
            }
            match self.conflicts(repo, &pull.base, &pull.head_sha).await {
                Ok(files) => (!files.is_empty()).then_some(false),
                Err(e) => {
                    tracing::debug!("whether {} merges: {e:#}", pull.url);
                    None
                }
            }
        };
        let (checks, reviews, mergeable) = tokio::join!(
            self.checks(repo, &pull.head_sha),
            self.reviews(repo, &pull),
            mergeable
        );
        let (checks, reviews) = (checks?, reviews?);
        Ok(PullStatus {
            pull,
            checks,
            reviews,
            mergeable,
        })
    }

    pub(crate) async fn checks(&self, repo: &str, sha: &str) -> anyhow::Result<Vec<Check>> {
        if sha.is_empty() {
            return Ok(Vec::new());
        }
        let path = self.repo_path(repo, &format!("/commits/{sha}/status"))?;
        let list = self
            .list(&path, &[], MAX_STATUS_PAGES, |mut page| {
                plain(page["statuses"].take())
            })
            .await?;
        if !list.complete {
            bail!("{} didn't give all of {sha}'s statuses", self.host);
        }
        let mut newest: BTreeMap<String, (u64, Check)> = BTreeMap::new();
        for status in list.items {
            let name = status["context"].as_str().unwrap_or_default().to_owned();
            let id = status["id"].as_u64().unwrap_or(0);
            if newest.get(&name).is_some_and(|(seen, _)| *seen >= id) {
                continue;
            }
            let state = match status["status"].as_str() {
                Some("success" | "warning" | "skipped") => CheckState::Success,
                Some("failure" | "error") => CheckState::Failure,
                _ => CheckState::Pending,
            };
            let url = status["target_url"].as_str().and_then(|url| self.link(url));
            newest.insert(name.clone(), (id, Check { name, state, url }));
        }
        Ok(newest.into_values().map(|(_, check)| check).collect())
    }

    /// A link the Forgejo gives, whole: its own CI's are paths on it. None for what isn't a web page's.
    fn link(&self, url: &str) -> Option<String> {
        if url.starts_with('/') && !url.starts_with("//") {
            return Some(format!("https://{}{url}", self.host));
        }
        (url.starts_with("https://") || url.starts_with("http://")).then(|| url.to_owned())
    }

    async fn reviews(&self, repo: &str, pull: &Pull) -> anyhow::Result<Vec<Review>> {
        let path = self.repo_path(repo, &format!("/pulls/{}/reviews", pull.number))?;
        let reviews = self.whole_list(&path, &[], MAX_STATUS_PAGES).await?;
        Ok(reviews
            .iter()
            .filter(|review| review["dismissed"].as_bool() != Some(true))
            .filter_map(|review| {
                let state = match review["state"].as_str()? {
                    "APPROVED" if review["stale"].as_bool() != Some(true) => ReviewState::Approved,
                    "REQUEST_CHANGES" => ReviewState::ChangesRequested,
                    "COMMENT" => ReviewState::Commented,
                    _ => return None,
                };
                Some(Review {
                    id: review["id"].as_u64()?.to_string(),
                    author: review["user"]["login"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    state,
                    body: review["body"].as_str().unwrap_or_default().to_owned(),
                    url: review["html_url"]
                        .as_str()
                        .and_then(|url| self.link(url))
                        .unwrap_or_else(|| pull.url.clone()),
                })
            })
            .collect())
    }

    /// Opens a pull request between two branches of `repo`. A draft gets the usual prefix on its title; on a Forgejo
    /// set up with others it isn't one, which the `Pull` given back says.
    pub async fn create_pull(&self, repo: &str, pull: &NewPull) -> sloppod_contracts::Result<Pull> {
        self.open_new(repo, pull).await.map_err(crate::err)
    }

    async fn open_new(&self, repo: &str, pull: &NewPull) -> anyhow::Result<Pull> {
        if pull.head.contains(':') {
            bail!("the head has to be a branch of {repo}, not {}", pull.head);
        }
        let payload = json!({
            "title": titled(&pull.title, pull.draft)?,
            "body": without_agent_credits(&pull.body),
            "base": pull.base,
            "head": pull.head,
        });
        let path = self.repo_path(repo, "/pulls")?;
        let opened = self.send(Method::POST, &path, &payload).await?;
        self.read_pull(repo, &opened)
    }

    /// Changes an open pull request. A new title keeps a draft one, whatever prefix the title given has or lacks, and
    /// `ready` takes the prefix off.
    pub async fn update_pull(
        &self,
        repo: &str,
        number: u64,
        change: &PullChange,
    ) -> sloppod_contracts::Result<()> {
        self.change_pull(repo, number, change)
            .await
            .map_err(crate::err)
    }

    async fn change_pull(
        &self,
        repo: &str,
        number: u64,
        change: &PullChange,
    ) -> anyhow::Result<()> {
        let mut payload = json!({});
        if change.title.is_some() || change.ready {
            let now = self.raw_pull(repo, number).await?;
            let now = self.read_pull(repo, &now)?;
            let title = titled(
                change.title.as_ref().unwrap_or(&now.title),
                now.draft && !change.ready,
            )?;
            if change.title.is_some() || now.draft {
                payload["title"] = json!(title);
            }
        }
        if let Some(body) = &change.body {
            payload["body"] = json!(without_agent_credits(body));
        }
        if let Some(open) = change.open {
            payload["state"] = json!(open_state(open));
        }
        if payload == json!({}) {
            return Ok(());
        }
        let path = self.repo_path(repo, &format!("/pulls/{number}"))?;
        let changed = self.send(Method::PATCH, &path, &payload).await?;
        if change.ready && self.read_pull(repo, &changed)?.draft {
            bail!(
                "#{number} is still a draft: {} marks them with a prefix sloppod doesn't know; take it off its title",
                self.host
            );
        }
        Ok(())
    }

    /// Schedules the merge of `number` for when its checks succeed, having checked that its head is `sha`; one whose
    /// checks have already is merged now, at `sha`. The Forgejo doesn't hold a scheduled one to that commit: whoever
    /// lets a push to its branch through cancels it first ([`Forgejo::cancel_auto_merge`]). A push that lands while
    /// it's being scheduled cancels it here.
    pub async fn schedule_merge(
        &self,
        repo: &str,
        number: u64,
        sha: &str,
    ) -> sloppod_contracts::Result<()> {
        self.schedule(repo, number, sha).await.map_err(crate::err)
    }

    async fn schedule(&self, repo: &str, number: u64, sha: &str) -> anyhow::Result<()> {
        let (pull, info) = tokio::try_join!(self.raw_pull(repo, number), async {
            self.get_json(&self.repo_path(repo, "")?, &[]).await
        })?;
        let pull = self.read_pull(repo, &pull)?;
        if pull.state != PullState::Open {
            bail!("#{number} isn't open");
        }
        if !pull.head_sha.eq_ignore_ascii_case(sha) {
            bail!("#{number} is at {}, not {sha}", pull.head_sha);
        }
        let payload = json!({
            "Do": merge_style(&info)?,
            "merge_when_checks_succeed": true,
            "head_commit_id": sha,
            "MergeTitleField": format!("{} (#{number})", pull.title),
            "MergeMessageField": without_agent_credits(&pull.body).trim(),
        });
        let path = self.repo_path(repo, &format!("/pulls/{number}/merge"))?;
        let ask = Ask {
            payload: Some(&payload),
            ..Ask::default()
        };
        let answer = self.ask(Method::POST, &path, ask).await?;
        let scheduled_before =
            answer.status == StatusCode::CONFLICT && answer.message.contains("already scheduled");
        if !scheduled_before {
            answer.ok()?;
        }
        let after = self.raw_pull(repo, number).await;
        let after = after.and_then(|pull| self.read_pull(repo, &pull));
        match after {
            Ok(after) if after.head_sha.eq_ignore_ascii_case(sha) => Ok(()),
            Ok(after) if after.state == PullState::Merged => Ok(()),
            moved => {
                let cancelled = self.cancel(repo, number, None).await;
                let why = match moved {
                    Ok(after) => format!("#{number} moved to {} meanwhile", after.head_sha),
                    Err(e) => format!("#{number} couldn't be read again: {e:#}"),
                };
                match cancelled {
                    Ok(_) => bail!("{why}; its merge was cancelled"),
                    Err(e) => bail!("{why}, and its merge couldn't be cancelled: {e:#}"),
                }
            }
        }
    }

    /// Cancels the scheduled merge of every open pull request from `branch` of `repo`: the ones that had one. An error
    /// means that one may still be scheduled.
    pub async fn cancel_auto_merge(
        &self,
        repo: &str,
        branch: &str,
    ) -> sloppod_contracts::Result<Vec<u64>> {
        let cancelling = async {
            let pulls = self.pulls_from(repo, branch).await?;
            let had: Vec<(u64, bool)> = futures::stream::iter(pulls)
                .map(|pull| async move {
                    // Just listed, so a 404 is about its merge and not the pull request.
                    let had = self.cancel(repo, pull.number, Some(AUTHZ_TIMEOUT)).await?;
                    anyhow::Ok((pull.number, had))
                })
                .buffered(AT_ONCE)
                .try_collect()
                .await?;
            anyhow::Ok(had)
        };
        let had = tokio::time::timeout(CANCEL_TIMEOUT, cancelling)
            .await
            .with_context(|| format!("{} took too long to cancel scheduled merges", self.host))
            .and_then(|had| had)
            .map_err(crate::err)?;
        Ok(had
            .into_iter()
            .filter(|(_, had)| *had)
            .map(|(number, _)| number)
            .collect())
    }

    /// Cancels the scheduled merge of one pull request; whether it had one.
    pub async fn cancel_merge(&self, repo: &str, number: u64) -> sloppod_contracts::Result<bool> {
        let cancelling = async {
            let had = self.cancel(repo, number, None).await?;
            if !had {
                // The same 404 as for a pull request that isn't there, or that the token doesn't reach.
                self.raw_pull(repo, number).await?;
            }
            anyhow::Ok(had)
        };
        cancelling.await.map_err(crate::err)
    }

    async fn cancel(
        &self,
        repo: &str,
        number: u64,
        timeout: Option<Duration>,
    ) -> anyhow::Result<bool> {
        let path = self.repo_path(repo, &format!("/pulls/{number}/merge"))?;
        let ask = Ask {
            timeout,
            ..Ask::default()
        };
        let answer = self.ask(Method::DELETE, &path, ask).await?;
        match answer.status {
            StatusCode::NO_CONTENT => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(answer
                .refusal()
                .context(format!("cancelling the scheduled merge of #{number}"))),
        }
    }
}

/// How `repo`'s pull requests are merged: its default, or the first it allows.
fn merge_style(repo: &Value) -> anyhow::Result<&'static str> {
    let styles = [
        ("merge", "allow_merge_commits"),
        ("squash", "allow_squash_merge"),
        ("rebase", "allow_rebase"),
        ("rebase-merge", "allow_rebase_explicit"),
        ("fast-forward-only", "allow_fast_forward_only_merge"),
    ];
    let allowed: Vec<&str> = styles
        .iter()
        .filter(|(_, allow)| repo[*allow].as_bool() == Some(true))
        .map(|(style, _)| *style)
        .collect();
    let default = repo["default_merge_style"].as_str().unwrap_or_default();
    allowed
        .iter()
        .find(|style| **style == default)
        .or(allowed.first())
        .copied()
        .context("the repository allows no way of merging pull requests")
}
