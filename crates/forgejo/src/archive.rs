//! A repository's files at a commit, as the skills fetched from it take them.

use anyhow::{Context, bail};

use crate::Forgejo;
use crate::history::is_sha;

impl Forgejo {
    /// The commit `reference` names (a branch, a tag or a commit; `HEAD` for the default branch's), lowercased; none when
    /// the repository has no such thing.
    pub async fn commit_at(
        &self,
        repo: &str,
        reference: &str,
    ) -> sloppod_contracts::Result<Option<String>> {
        async {
            let reference = match reference {
                "HEAD" => self.default_branch_of(repo).await?,
                reference => reference.to_owned(),
            };
            self.commit_of(repo, &reference).await
        }
        .await
        .map_err(crate::err)
    }

    /// `repo` at the commit `sha`, as a gzipped tarball whose entries are all in one top directory, of at most `limit`
    /// bytes.
    pub async fn tarball(&self, repo: &str, sha: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
        if !is_sha(sha) {
            bail!("{sha} isn't a commit's whole sha");
        }
        let path = self.repo_path(repo, &format!("/archive/{sha}.tar.gz"))?;
        tracing::info!(as_user = self.login, host = self.host, method = "GET", %path, "runtime call with a Forgejo token");
        let mut token = reqwest::header::HeaderValue::from_str(&self.api_authorization())?;
        token.set_sensitive(true);
        let mut response = self
            .http
            .get(format!("{}/api/v1{path}", self.base))
            .header(reqwest::header::AUTHORIZATION, token)
            .send()
            .await
            .with_context(|| format!("couldn't reach {}", self.host))?;
        if !response.status().is_success() {
            bail!(
                "{} answered {} for {repo}'s archive at {sha}",
                self.host,
                response.status()
            );
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("{} stopped answering", self.host))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > limit {
                bail!("{repo} is over {} MiB as an archive", limit >> 20);
            }
        }
        Ok(body)
    }
}
