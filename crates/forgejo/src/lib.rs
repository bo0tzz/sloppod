//! A Forgejo as a forge (ADR 40): its REST API, acting with one access token.
//!
//! `repo` is always a repository's whole name, `host/owner/name`; a method given one on another host fails rather than
//! asking this Forgejo about it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use base64::Engine;
use sloppod_contracts::forge::{Comparison, Forge, RepoName};
use sloppod_contracts::{Error, Manifest, Result};
use sloppod_protocol::link::GitIdentity;
use tokio::sync::OnceCell;

mod archive;
mod diff;
mod history;
mod http;
mod inspect;
mod issues;
mod pulls;
mod runs;
#[cfg(any(test, feature = "test-util"))]
pub mod tests;

pub use inspect::TokenInfo;

/// A repository, a base commit and a head commit.
type CommitPair = (String, String, String);

/// A Forgejo, acted on as the account its token is of.
pub struct Forgejo {
    host: String,
    /// `https://<host>`; a fake one's address in tests.
    base: String,
    token: String,
    login: String,
    http: reqwest::Client,
    identity: OnceCell<GitIdentity>,
    /// What [`Forgejo::conflicts`] found, so a pair of commits that's waiting is worked out once.
    conflicts: Mutex<HashMap<CommitPair, Vec<String>>>,
}

/// Whether `host` can be a Forgejo's in a repository's name.
fn is_host(host: &str) -> bool {
    RepoName::parse(&format!("{host}/o/r")).is_some_and(|name| name.host == Some(host))
}

/// Whether `login` can be an account's on a Forgejo. It goes before a `:` in git's credentials.
fn is_login(login: &str) -> bool {
    !login.is_empty()
        && login
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl Forgejo {
    pub fn new(host: &str, token: String, login: String) -> anyhow::Result<Self> {
        Self::with_base(&format!("https://{host}"), host, token, login)
    }

    /// One whose requests go to `base` in place of `https://<host>`: a fake one, for tests.
    pub fn with_base(base: &str, host: &str, token: String, login: String) -> anyhow::Result<Self> {
        if !is_host(host) {
            bail!("{host:?} isn't a host a Forgejo can be on");
        }
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            bail!("the token is empty or has characters no Forgejo's token has");
        }
        Ok(Self {
            host: host.to_owned(),
            base: base.trim_end_matches('/').to_owned(),
            token,
            login,
            http: reqwest::Client::builder()
                .user_agent("sloppod")
                // One followed would take the token wherever it points.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()?,
            identity: OnceCell::new(),
            conflicts: Mutex::default(),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn login(&self) -> &str {
        &self.login
    }

    /// The `Authorization` header git's requests carry.
    pub fn git_authorization(&self) -> String {
        let pair = format!("{}:{}", self.login, self.token);
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(pair)
        )
    }

    /// The `Authorization` header the API's requests carry.
    pub fn api_authorization(&self) -> String {
        format!("token {}", self.token)
    }

    /// The diff from `base` to the commit `sha`, as of their merge base. A commit, unlike a branch, can't move
    /// between being named and being read. What's too big to show is left out, and the diff says so where it would be.
    pub async fn diff_to(&self, repo: &str, base: &str, sha: &str) -> anyhow::Result<String> {
        let changes = self
            .changes(repo, base, sha)
            .await?
            .with_context(|| format!("{base} or {sha} isn't on {repo}"))?;
        self.diff_of(repo, &changes).await
    }

    async fn diff_of(&self, repo: &str, changes: &history::Changes) -> anyhow::Result<String> {
        if changes.commits.is_empty() {
            return Ok(String::new());
        }
        self.diff(repo, &changes.merge_base, &changes.head_sha)
            .await
    }

    async fn comparison(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Comparison>> {
        let Some(changes) = self.changes(repo, base, head).await? else {
            return Ok(None);
        };
        Ok(Some(Comparison {
            diff: self.diff_of(repo, &changes).await?,
            ahead_by: changes.commits.len() as u64,
            commits: changes.commits,
            head_sha: changes.head_sha,
        }))
    }

    async fn paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Vec<String>>> {
        let Some(changes) = self.changes(repo, base, head).await? else {
            return Ok(None);
        };
        if changes.commits.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let files = self
            .changed_files(repo, &changes.merge_base, &changes.head_sha)
            .await?;
        Ok(Some(files.into_iter().map(|file| file.path).collect()))
    }

    async fn has_branch(&self, repo: &str, branch: &str) -> anyhow::Result<bool> {
        if self.branch(repo, branch).await?.is_some() {
            return Ok(true);
        }
        self.check_seen(repo).await?;
        Ok(false)
    }

    async fn default_branch_of(&self, repo: &str) -> anyhow::Result<String> {
        let info = self.get_json(&self.repo_path(repo, "")?, &[]).await?;
        info["default_branch"]
            .as_str()
            .filter(|branch| !branch.is_empty())
            .map(str::to_owned)
            .context("repository without default branch")
    }
}

/// With its causes, which a contract's error, being text, would lose.
fn err(e: anyhow::Error) -> Error {
    Error::new(format!("{e:#}"))
}

#[async_trait]
impl Forge for Forgejo {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("forgejo")
    }

    async fn default_branch(&self, repo: &str) -> Result<String> {
        self.default_branch_of(repo).await.map_err(err)
    }

    async fn branch_sha(&self, repo: &str, branch: &str) -> Result<String> {
        self.commit_of(repo, branch)
            .await
            .map_err(err)?
            .ok_or_else(|| Error::new(format!("{branch} isn't on {repo}")))
    }

    async fn branch_exists(&self, repo: &str, branch: &str) -> Result<bool> {
        self.has_branch(repo, branch).await.map_err(err)
    }

    async fn compare(&self, repo: &str, base: &str, head: &str) -> Result<Option<Comparison>> {
        self.comparison(repo, base, head).await.map_err(err)
    }

    async fn changed_paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<String>>> {
        self.paths(repo, base, head).await.map_err(err)
    }

    async fn open_pull_base(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> Result<Option<String>> {
        self.base_of_open_pull(repo, branch, pull)
            .await
            .map_err(err)
    }

    async fn descends_from(
        &self,
        repo: &str,
        ancestor: &str,
        commit: &str,
    ) -> Result<Option<bool>> {
        self.descends(repo, ancestor, commit).await.map_err(err)
    }
}
