//! How a session reads a pull request's checks and their logs, and re-runs a flaky one, on the forge its repository is
//! on (ADR 40): with `gh` on GitHub, and the API, through the authorizer, on a Forgejo.

use sloppod_contracts::forge::RepoName;

/// What a session is told to do about a pull request's failed checks.
pub fn failed_checks(repo: &str, number: u64) -> String {
    let Some(RepoName {
        host: Some(host),
        path,
    }) = RepoName::parse(repo)
    else {
        return format!(
            "see them with `gh pr checks {number} --repo {repo}` and the logs with `gh run view <run> --repo {repo} \
             --log-failed`. If a failure isn't your change's (a flaky check), re-run it with `gh run rerun <run> \
             --repo {repo} --failed` rather than pushing."
        );
    };
    let api = format!("https://{host}/api/v1/repos/{path}");
    format!(
        "see them with `curl -s {api}/pulls/{number}` (its `head.sha`) and `curl -s {api}/commits/<head sha>/status`, \
         the runs on it with `curl -s '{api}/actions/runs?head_sha=<head sha>'`, a run's jobs with \
         `curl -s {api}/actions/runs/<run id>/jobs` and a job's log with `curl -s {api}/actions/jobs/<job id>/logs`. \
         If a failure isn't your change's (a flaky check), re-run it with \
         `curl -s -X POST {api}/actions/runs/<run id>/rerun` (or `/actions/jobs/<job id>/rerun`) rather than pushing. \
         sloppod adds the token; Forgejo 15 has no jobs, logs or re-runs in its API."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_how_on_the_repositorys_own_forge() {
        assert_eq!(
            failed_checks("o/r", 7),
            "see them with `gh pr checks 7 --repo o/r` and the logs with `gh run view <run> --repo o/r --log-failed`. \
             If a failure isn't your change's (a flaky check), re-run it with `gh run rerun <run> --repo o/r --failed` \
             rather than pushing."
        );
        let github = failed_checks("o/r", 7);
        assert!(github.contains("`gh pr checks 7 --repo o/r`"), "{github}");
        let forgejo = failed_checks("git.example.com/o/r", 7);
        assert!(!forgejo.contains("gh "), "{forgejo}");
        assert!(
            forgejo
                .contains("https://git.example.com/api/v1/repos/o/r/actions/runs/<run id>/rerun"),
            "{forgejo}"
        );
    }
}
