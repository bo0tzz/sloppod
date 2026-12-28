//! Commits compared: what one has that another doesn't, and where they parted.
//!
//! A Forgejo's comparison gives the commits and their count, but not the merge base. It also gives none, as if there
//! were nothing to compare, for two commits whose histories have nothing in common (seen on 17: `git merge-base` fails
//! and the count stays 0). So a count of 0 never says that one commit has the other in its history: [`in_history`]
//! asks that on its own.
//!
//! [`in_history`]: Forgejo::in_history

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, bail};
use futures::{StreamExt, TryStreamExt};
use reqwest::{Method, StatusCode};
use serde_json::Value;

use crate::Forgejo;
use crate::http::{AT_ONCE, AUTHZ_TIMEOUT, Ask, branch_in_path, plain, segment};

/// Leaves out what sloppod doesn't read of a commit and a Forgejo works out for each: statistics, the files changed
/// and whether its signature holds.
const BARE: [(&str, &str); 3] = [
    ("stat", "false"),
    ("files", "false"),
    ("verification", "false"),
];
/// The most places a branch may have parted from its base and merged it again. Each is asked about.
const MAX_PARTINGS: usize = 200;

/// What a commit has that another doesn't.
pub(crate) struct Changes {
    pub base_sha: String,
    pub head_sha: String,
    /// Each commit's sha and message, oldest first.
    pub commits: Vec<(String, String)>,
    /// Where they parted; `head` itself when it has nothing `base` doesn't.
    pub merge_base: String,
}

/// Whether `text` is a commit's whole sha, SHA-1 or SHA-256.
pub(crate) fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha_of(value: &Value) -> anyhow::Result<String> {
    value
        .as_str()
        .filter(|sha| is_sha(sha))
        .map(str::to_ascii_lowercase)
        .context("the Forgejo gave a commit without its sha")
}

impl Forgejo {
    /// The commit `reference` names: a whole sha, else a branch, else whatever git reads it as (a tag, a short sha).
    pub(crate) async fn commit_of(
        &self,
        repo: &str,
        reference: &str,
    ) -> anyhow::Result<Option<String>> {
        if !is_sha(reference)
            && let Some(sha) = self.branch(repo, reference).await?
        {
            return Ok(Some(sha));
        }
        let path = self.repo_path(repo, &format!("/git/commits/{}", segment(reference)))?;
        let answer = self.get(&path, &BARE).await?;
        if answer.is_missing() || answer.status == StatusCode::UNPROCESSABLE_ENTITY {
            return Ok(None);
        }
        let sha = sha_of(&answer.ok()?.json::<Value>()?["sha"])?;
        if is_sha(reference) && !sha.eq_ignore_ascii_case(reference) {
            bail!("{} gave another commit than the one asked for", self.host);
        }
        Ok(Some(sha))
    }

    /// The commit the branch called exactly `branch` is at.
    pub(crate) async fn branch(&self, repo: &str, branch: &str) -> anyhow::Result<Option<String>> {
        let path = self.repo_path(repo, &format!("/branches/{}", branch_in_path(branch)))?;
        let answer = self.get(&path, &[]).await?;
        if answer.is_missing() {
            return Ok(None);
        }
        let found: Value = answer.ok()?.json()?;
        if found["name"] != branch {
            bail!("{} gave another branch than {branch}", self.host);
        }
        sha_of(&found["commit"]["id"]).map(Some)
    }

    /// Whether `commit` is `ancestor` or has it in its history; `None` when the Forgejo doesn't have one of them.
    /// Both are whole shas. It counts the commits `ancestor` reaches that `commit` doesn't, `ancestor` itself being the
    /// first: only an answer saying there are none makes it true.
    pub(crate) async fn in_history(
        &self,
        repo: &str,
        ancestor: &str,
        commit: &str,
        timeout: Option<Duration>,
    ) -> anyhow::Result<Option<bool>> {
        if !is_sha(ancestor) || !is_sha(commit) {
            bail!("only whole commit ids can be compared");
        }
        let ask = |query| Ask {
            query,
            timeout,
            ..Ask::default()
        };
        // Asked for on its own, since a missing commit to leave out is only a server error in the other answer; and at
        // the same time, since the authorizer has no time for one after the other.
        let commit_path = self.repo_path(repo, &format!("/git/commits/{commit}"))?;
        let mut query = vec![("sha", ancestor), ("not", commit), ("limit", "1")];
        query.extend(BARE);
        let beyond_path = self.repo_path(repo, "/commits")?;
        let (found, answer) = tokio::try_join!(
            self.ask(Method::GET, &commit_path, ask(&BARE)),
            self.ask(Method::GET, &beyond_path, ask(&query))
        )?;
        if found.is_missing() {
            return Ok(None);
        }
        let found = sha_of(&found.ok()?.json::<Value>()?["sha"])?;
        if !found.eq_ignore_ascii_case(commit) {
            bail!("{} gave another commit than the one asked for", self.host);
        }
        if ancestor.eq_ignore_ascii_case(commit) {
            return Ok(Some(true));
        }
        if answer.is_missing() {
            return Ok(None);
        }
        let answer = answer.ok()?;
        let beyond = answer
            .total
            .with_context(|| format!("{} didn't say how many commits there are", self.host))?;
        let listed = plain(answer.json()?)
            .with_context(|| format!("{} answered with something unexpected", self.host))?;
        if (beyond == 0) != listed.is_empty() {
            bail!(
                "{} contradicts itself about {ancestor}'s history",
                self.host
            );
        }
        Ok(Some(beyond == 0))
    }

    /// What `head` has that `base` doesn't, each a branch or a commit; `None` when the Forgejo doesn't have one of
    /// them. Both are pinned to commits first, so neither moves while they're read.
    pub(crate) async fn changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Changes>> {
        let (base_sha, head_sha) =
            tokio::try_join!(self.commit_of(repo, base), self.commit_of(repo, head))?;
        let (Some(base_sha), Some(head_sha)) = (base_sha, head_sha) else {
            self.check_seen(repo).await?;
            return Ok(None);
        };
        let none = |base_sha: String, head_sha: String| {
            Some(Changes {
                merge_base: head_sha.clone(),
                base_sha,
                head_sha,
                commits: Vec::new(),
            })
        };
        if base_sha == head_sha {
            return Ok(none(base_sha, head_sha));
        }
        let path = self.repo_path(repo, &format!("/compare/{base_sha}...{head_sha}"))?;
        let answer = self
            .get(&path, &[("files", "false"), ("verification", "false")])
            .await?;
        if answer.is_missing() {
            return Ok(None);
        }
        let comparison: Value = answer.ok()?.json()?;
        let total = comparison["total_commits"]
            .as_u64()
            .with_context(|| format!("{} compared without counting commits", self.host))?;
        let newest_first = comparison["commits"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if newest_first.len() as u64 != total {
            bail!("{} didn't give every commit it counted", self.host);
        }
        if total == 0 {
            if self.in_history(repo, &head_sha, &base_sha, None).await? != Some(true) {
                bail!("{base} and {head} have no history in common on {repo}");
            }
            return Ok(none(base_sha, head_sha));
        }
        let mut commits = Vec::new();
        let mut parents: Vec<String> = Vec::new();
        for commit in newest_first {
            let message = commit["commit"]["message"].as_str().unwrap_or_default();
            commits.push((sha_of(&commit["sha"])?, message.trim_end().to_owned()));
            for parent in commit["parents"].as_array().into_iter().flatten() {
                parents.push(sha_of(&parent["sha"])?);
            }
        }
        if commits[0].0 != head_sha {
            bail!("{} compared another commit than {head_sha}", self.host);
        }
        let ahead: HashSet<&str> = commits.iter().map(|(sha, _)| sha.as_str()).collect();
        let mut seen = HashSet::new();
        parents.retain(|parent| !ahead.contains(parent.as_str()) && seen.insert(parent.clone()));
        let merge_base = self.newest_of(repo, parents).await?;
        commits.reverse();
        Ok(Some(Changes {
            base_sha,
            head_sha,
            commits,
            merge_base,
        }))
    }

    /// Of commits that `base` has and `head` builds on, the one that has all the others in its history: the merge base
    /// the Forgejo compared from. What it listed is `head`'s history without the merge base's, so every parent left out
    /// of the list is in the merge base's history, and the merge base is among them.
    async fn newest_of(&self, repo: &str, mut left: Vec<String>) -> anyhow::Result<String> {
        if left.len() > MAX_PARTINGS {
            bail!(
                "the branch merged its base more than {MAX_PARTINGS} times, more than sloppod can compare on {}",
                self.host
            );
        }
        // The newest merge of the base comes first, so this is mostly one round.
        while left.len() > 1 {
            let newest = left.remove(0);
            let within: Vec<(String, Option<bool>)> = futures::stream::iter(left)
                .map(|commit| {
                    let newest = &newest;
                    async move {
                        let within = self.in_history(repo, &commit, newest, None).await?;
                        anyhow::Ok((commit, within))
                    }
                })
                .buffered(AT_ONCE)
                .try_collect()
                .await?;
            left = Vec::new();
            for (commit, within) in within {
                if !within.with_context(|| format!("{} lost {commit} meanwhile", self.host))? {
                    left.push(commit);
                }
            }
            if left.is_empty() {
                return Ok(newest);
            }
        }
        left.pop()
            .with_context(|| format!("{} compared commits without a merge base", self.host))
    }

    /// [`Forgejo::in_history`] as the authorizer asks it, in time for its own deadline.
    pub(crate) async fn descends(
        &self,
        repo: &str,
        ancestor: &str,
        commit: &str,
    ) -> anyhow::Result<Option<bool>> {
        self.in_history(repo, ancestor, commit, Some(AUTHZ_TIMEOUT))
            .await
    }
}
