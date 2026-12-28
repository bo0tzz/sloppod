//! GitHub as a forge (ADR 40).

use async_trait::async_trait;
use sloppod_contracts::forge::{Comparison, Forge};
use sloppod_contracts::{Error, Manifest, Result};

use crate::GitHubApp;

/// With its causes, which a contract's error, being text, would lose.
fn err(e: anyhow::Error) -> Error {
    Error::new(format!("{e:#}"))
}

#[async_trait]
impl Forge for GitHubApp {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("github")
    }

    async fn default_branch(&self, repo: &str) -> Result<String> {
        GitHubApp::default_branch(self, repo).await.map_err(err)
    }

    async fn branch_sha(&self, repo: &str, branch: &str) -> Result<String> {
        GitHubApp::branch_sha(self, repo, branch).await.map_err(err)
    }

    async fn branch_exists(&self, repo: &str, branch: &str) -> Result<bool> {
        GitHubApp::branch_exists(self, repo, branch)
            .await
            .map_err(err)
    }

    async fn compare(&self, repo: &str, base: &str, head: &str) -> Result<Option<Comparison>> {
        self.compare_if_found(repo, base, head).await.map_err(err)
    }

    async fn changed_paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<String>>> {
        GitHubApp::changed_paths(self, repo, base, head)
            .await
            .map_err(err)
    }

    async fn open_pull_base(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> Result<Option<String>> {
        GitHubApp::open_pull_base(self, repo, branch, pull)
            .await
            .map_err(err)
    }

    async fn descends_from(
        &self,
        repo: &str,
        ancestor: &str,
        commit: &str,
    ) -> Result<Option<bool>> {
        GitHubApp::descends_from(self, repo, ancestor, commit)
            .await
            .map_err(err)
    }
}
