//! CI runs, as far as whether a session may act on one, and a pull request's checks.

use anyhow::Context;
use serde_json::Value;
use sloppod_contracts::forge::{Check, Pull, RunHead, RunRef};
use sloppod_contracts::same_repo;

use crate::Forgejo;
use crate::pulls::has_no_branch;

impl Forgejo {
    /// A pull request and its head's checks, as [`Forgejo::pull_status`] reads them, without its reviews or whether it
    /// merges.
    pub async fn pull_checks(
        &self,
        repo: &str,
        number: u64,
    ) -> sloppod_contracts::Result<(Pull, Vec<Check>)> {
        let pull = self.pull(repo, number).await?;
        let checks = self
            .checks(repo, &pull.head_sha)
            .await
            .map_err(crate::err)?;
        Ok((pull, checks))
    }

    /// Which branch and commit a workflow run, or the run a job is of, ran on; none when there's no such run. (15 has
    /// no jobs in its API, so there one is never found.) A run for a pull request is its head's, in a fork when that's
    /// where it is. What can't be told to be a branch of a repository comes without one, so a caller comparing it with
    /// what a session was granted refuses it.
    pub async fn run_head(
        &self,
        repo: &str,
        run: RunRef,
    ) -> sloppod_contracts::Result<Option<RunHead>> {
        self.head_of_run(repo, run).await.map_err(crate::err)
    }

    async fn head_of_run(&self, repo: &str, run: RunRef) -> anyhow::Result<Option<RunHead>> {
        let id = match run {
            RunRef::Run(id) => id,
            RunRef::Job(id) => {
                let path = self.repo_path(repo, &format!("/actions/jobs/{id}"))?;
                let answer = self.get(&path, &[]).await?;
                if answer.is_missing() {
                    return Ok(None);
                }
                let job: Value = answer.ok()?.json()?;
                job["run_id"].as_u64().context("job without run_id")?
            }
        };
        let path = self.repo_path(repo, &format!("/actions/runs/{id}"))?;
        let answer = self.get(&path, &[]).await?;
        if answer.is_missing() {
            return Ok(None);
        }
        let run: Value = answer.ok()?.json()?;
        let (repo, branch) = self.branch_of_run(repo, &run).unwrap_or_default();
        Ok(Some(RunHead {
            repo,
            branch,
            sha: run["commit_sha"].as_str().unwrap_or_default().to_owned(),
        }))
    }

    /// The repository and the branch a run is of; none when that can't be told.
    fn branch_of_run(&self, repo: &str, run: &Value) -> Option<(String, String)> {
        let payload: Value =
            serde_json::from_str(run["event_payload"].as_str().unwrap_or_default())
                .unwrap_or_default();
        let prettyref = run["prettyref"].as_str()?;
        let from_fork = run["is_fork_pull_request"].as_bool() != Some(false);
        // A run on a pull request's own ref is its head branch's, `pull_request_target`'s too. One that's only about a
        // pull request, as for a comment on it, runs on the default branch and is that one's, below.
        if from_fork || prettyref.starts_with('#') {
            let pull = &payload["pull_request"];
            let head = &pull["head"];
            let name = format!("{}/{}", self.host, head["repo"]["full_name"].as_str()?);
            if has_no_branch(pull) || from_fork && same_repo(&name, repo) {
                return None;
            }
            return Some((name, head["label"].as_str()?.to_owned()));
        }
        // A tag can be called what a branch is, and only the ref in the event tells which it is.
        let branch = match payload["ref"].as_str() {
            Some(name) => name.strip_prefix("refs/heads/")?,
            None if ["event", "trigger_event"]
                .iter()
                .any(|e| run[e] == "release") =>
            {
                return None;
            }
            // What's left without a ref runs on the default branch or a pull request's base.
            None => prettyref,
        };
        Some((repo.to_owned(), branch.to_owned()))
    }
}
