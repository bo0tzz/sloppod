//! Forges: where repositories live, and what the runtime reads of them whichever forge that is (ADR 40).
//!
//! A repository's name says which forge it's on: `owner/name` is GitHub's, and one on any other forge starts with its
//! host, `git.example.com/owner/name`. Everything that takes a name apart or links to what it names does it here.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{Manifest, Result, is_repo_name};

/// GitHub's host, which no repository's name carries: `owner/name` already says it.
pub const GITHUB_HOST: &str = "github.com";

/// A repository's name, taken apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoName<'a> {
    /// The forge's host; none on GitHub.
    pub host: Option<&'a str>,
    /// `owner/name`, as the forge itself names it.
    pub path: &'a str,
}

impl<'a> RepoName<'a> {
    /// Reads `owner/name` or `host/owner/name`; none for anything else. What it reads is safe to put in a URL or a path
    /// as it is. Each repository has one name but for its case ([`crate::same_repo`]), so a second spelling can't pass
    /// a comparison with a grant: GitHub's host is refused, as are a port and a name ending in `.git`.
    pub fn parse(repo: &'a str) -> Option<Self> {
        if is_repo_name(repo) {
            return Some(Self {
                host: None,
                path: repo,
            });
        }
        let (host, path) = repo.split_once('/')?;
        let (owner, name) = path.split_once('/')?;
        (is_forge_host(host) && is_hosted_part(owner, 40) && is_hosted_part(name, 100)).then_some(
            Self {
                host: Some(host),
                path,
            },
        )
    }

    /// The repository's page.
    pub fn url(&self) -> String {
        format!("https://{}/{}", self.host.unwrap_or(GITHUB_HOST), self.path)
    }

    pub fn pull_url(&self, number: u64) -> String {
        let pull = if self.host.is_some() { "pulls" } else { "pull" };
        format!("{}/{pull}/{number}", self.url())
    }

    pub fn issue_url(&self, number: u64) -> String {
        format!("{}/issues/{number}", self.url())
    }
}

/// Whether `repo` is on a forge other than GitHub, by its name.
pub fn is_hosted(repo: &str) -> bool {
    RepoName::parse(repo).is_some_and(|repo| repo.host.is_some())
}

/// What the forge `repo` is on is called, in messages: a host other than GitHub's is a Forgejo (ADR 40).
pub fn forge_of(repo: &str) -> &'static str {
    if is_hosted(repo) { "Forgejo" } else { "GitHub" }
}

/// Whether `host` can be a forge's in a repository's name: a DNS name of at least two labels, not GitHub's or one under
/// it, and not an address.
fn is_forge_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    let labels: Vec<&str> = lower.split('.').collect();
    host.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|top| !top.chars().all(|c| c.is_ascii_digit()))
        && lower != GITHUB_HOST
        && !lower.ends_with(".github.com")
}

/// Whether `part` is an owner or a repository on a forge other than GitHub, of at most `longest` characters: what
/// Forgejo allows in one. It keeps `.git` and `.wiki` at the end of a name for itself.
fn is_hosted_part(part: &str, longest: usize) -> bool {
    let lower = part.to_ascii_lowercase();
    (1..=longest).contains(&part.len())
        && !matches!(part, "." | "..")
        && !lower.ends_with(".git")
        && !lower.ends_with(".wiki")
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// What a branch or commit has that its base doesn't.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    /// From their merge base.
    pub diff: String,
    /// Each commit's sha and message, oldest first.
    pub commits: Vec<(String, String)>,
    pub ahead_by: u64,
    /// The commit `head` resolved to.
    pub head_sha: String,
}

/// Whether a pull request is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pull {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub body: String,
    pub state: PullState,
    pub draft: bool,
    pub author: String,
    pub base: String,
    /// The head's branch, and the repository it's on (its whole name); none when that's gone.
    pub head: String,
    pub head_repo: Option<String>,
    pub head_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewPull {
    pub title: String,
    pub body: String,
    pub base: String,
    pub head: String,
    pub draft: bool,
}

/// What changes on an open pull request; what's none stays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullChange {
    pub title: Option<String>,
    pub body: Option<String>,
    pub open: Option<bool>,
    /// Marks a draft ready for review.
    pub ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub body: String,
    pub open: bool,
    pub labels: Vec<String>,
}

/// What changes on an issue; what's none or empty stays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueChange {
    pub title: Option<String>,
    pub body: Option<String>,
    pub open: Option<bool>,
    /// By name; one the repository doesn't have is made.
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Pending,
    Success,
    Failure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub id: String,
    pub author: String,
    pub state: ReviewState,
    pub body: String,
    pub url: String,
}

/// A pull request with what following it watches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullStatus {
    pub pull: Pull,
    pub checks: Vec<Check>,
    pub reviews: Vec<Review>,
    /// None while the forge hasn't worked it out.
    pub mergeable: Option<bool>,
}

/// A CI run, or one of its jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunRef {
    Run(u64),
    Job(u64),
}

/// Where a CI run ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHead {
    /// The repository its branch is on, a fork's for a fork's pull request.
    pub repo: String,
    pub branch: String,
    pub sha: String,
}

/// Reads repositories on a forge, acting as one of a user's identities there (ADR 29, ADR 40). `repo` is the
/// repository's whole name, its host included when it has one.
#[async_trait]
pub trait Forge: Send + Sync {
    fn manifest(&self) -> Manifest;
    async fn default_branch(&self, repo: &str) -> Result<String>;
    /// The commit a branch (or commit) is at; an error when there's none.
    async fn branch_sha(&self, repo: &str, branch: &str) -> Result<String>;
    /// Whether the forge has `branch`; an error when it can't say.
    async fn branch_exists(&self, repo: &str, branch: &str) -> Result<bool>;
    /// `head` compared with `base`; none when the forge doesn't have one of them.
    async fn compare(&self, repo: &str, base: &str, head: &str) -> Result<Option<Comparison>>;
    /// The files `head` changes against `base`, both names of a renamed one; none when the forge doesn't have one of
    /// them.
    async fn changed_paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<String>>>;
    /// The base of the open pull request from `branch`: `pull`'s if it's still open from there, otherwise any's.
    async fn open_pull_base(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> Result<Option<String>>;
    /// Whether `commit` is `ancestor` or has it in its history; none when the forge doesn't have one of them.
    async fn descends_from(&self, repo: &str, ancestor: &str, commit: &str)
    -> Result<Option<bool>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_which_forge_it_is_on() {
        let github = RepoName::parse("o/r.js").unwrap();
        assert_eq!((github.host, github.path), (None, "o/r.js"));
        let hosted = RepoName::parse("git.example.com/some_one/r.js").unwrap();
        assert_eq!(
            (hosted.host, hosted.path),
            (Some("git.example.com"), "some_one/r.js")
        );
    }

    #[test]
    fn a_repository_has_one_name() {
        for other in [
            "github.com/o/r",
            "GitHub.com/o/r",
            "www.github.com/o/r",
            "api.github.com/o/r",
            "git.example.com:443/o/r",
            "git.example.com./o/r",
            "git.example.com/o/r.git",
            "git.example.com/o/r.GIT",
            "https://git.example.com/o/r",
        ] {
            assert_eq!(RepoName::parse(other), None, "{other}");
        }
    }

    #[test]
    fn what_a_name_is_made_of_is_safe_in_a_url() {
        for bad in [
            "",
            "r",
            "/o/r",
            "git.example.com/o",
            "git.example.com/o/",
            "git.example.com//r",
            "git.example.com/../r",
            "git.example.com/o/..",
            "git.example.com/o/r/pulls",
            "git.example.com/o/r?x=1",
            "git.example.com/o/r#1",
            "git.example.com/o/r%2f",
            "user@git.example.com/o/r",
            "localhost/o/r",
            "10.0.0.1/o/r",
            "-git.example.com/o/r",
            "git..example.com/o/r",
            "git.example.com/o/r.wiki",
        ] {
            assert_eq!(RepoName::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn links_are_the_forges_own() {
        let github = RepoName::parse("o/r").unwrap();
        assert_eq!(github.pull_url(7), "https://github.com/o/r/pull/7");
        assert_eq!(github.issue_url(7), "https://github.com/o/r/issues/7");
        let hosted = RepoName::parse("git.example.com/o/r").unwrap();
        assert_eq!(hosted.url(), "https://git.example.com/o/r");
        assert_eq!(hosted.pull_url(7), "https://git.example.com/o/r/pulls/7");
        assert_eq!(hosted.issue_url(7), "https://git.example.com/o/r/issues/7");
    }
}
