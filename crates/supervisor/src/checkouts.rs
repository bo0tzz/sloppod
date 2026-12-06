//! What of the session's work is only in its workspace (ADR 25): changes not committed, and commits not on any remote.
//! Archiving a session removes its volume, so the runtime holds back one whose checkouts have such work, and nudges
//! the agent to push it when a turn ends with some.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use sloppod_protocol::link::{Checkout, FromSupervisor};
use tokio::process::Command;

/// How long one git command may take; a checkout that doesn't answer in time makes the report incomplete.
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// What a report found, and whether it's all there is: a repository or checkout that couldn't be read (a git command
/// failed or timed out) makes it incomplete, and the runtime then can't take it as showing nothing unpushed.
#[derive(Debug, Default)]
pub struct Report {
    pub checkouts: Vec<Checkout>,
    pub complete: bool,
}

/// A `Checkouts` message: a report taken now; `last` as the pod stops, once the agent has.
pub async fn message(
    env: &[(String, String)],
    workdir: &Path,
    requested: bool,
    last: bool,
) -> FromSupervisor {
    let taken_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let Report {
        checkouts,
        complete,
    } = report(env, workdir).await;
    FromSupervisor::Checkouts {
        checkouts,
        requested,
        complete,
        taken_at,
        last,
    }
}

/// The state of each repository directly under `workdir`, and of each of its worktrees, wherever they are. Clones
/// further down (scratch clones in `tmp`, say) aren't the session's work.
pub async fn report(env: &[(String, String)], workdir: &Path) -> Report {
    let Some((trees, mut complete)) = trees(env, workdir).await else {
        return Report::default();
    };
    let mut checkouts = Vec::new();
    for tree in trees {
        match state(env, workdir, &tree).await {
            Some(checkout) => checkouts.push(checkout),
            None => complete = false,
        }
    }
    Report {
        checkouts,
        complete,
    }
}

/// The session's checkouts: each repository directly under `workdir` and each of its worktrees, wherever they are,
/// with whether all of them could be listed. `None` when `workdir` can't be read.
pub async fn trees(env: &[(String, String)], workdir: &Path) -> Option<(BTreeSet<PathBuf>, bool)> {
    let entries = std::fs::read_dir(workdir).ok()?;
    let mut repos: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join(".git").exists())
        .collect();
    repos.sort();
    let mut complete = true;
    // A worktree directly under `workdir` is listed by its repository too.
    let mut trees = BTreeSet::new();
    for repo in repos {
        match worktrees(env, &repo).await {
            Some(listed) => trees.extend(listed),
            None => complete = false,
        }
    }
    Some((trees, complete))
}

/// The repository's worktrees, its main one included; `None` when git can't list them.
async fn worktrees(env: &[(String, String)], repo: &Path) -> Option<Vec<PathBuf>> {
    let list = git(env, repo, &["worktree", "list", "--porcelain"]).await?;
    Some(
        list.lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .collect(),
    )
}

async fn state(env: &[(String, String)], workdir: &Path, tree: &Path) -> Option<Checkout> {
    let status = git(
        env,
        tree,
        &["status", "--porcelain", "--untracked-files=normal"],
    )
    .await?;
    let head = git(env, tree, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .await
        .map(|head| head.trim().to_owned())
        .filter(|head| !head.is_empty());
    let unpushed = match head {
        Some(_) => git(
            env,
            tree,
            &["rev-list", "--count", "HEAD", "--not", "--remotes"],
        )
        .await?
        .trim()
        .parse()
        .ok()?,
        None => 0,
    };
    let path = tree.strip_prefix(workdir).unwrap_or(tree);
    Some(Checkout {
        path: path.to_string_lossy().into_owned(),
        head,
        uncommitted: !status.trim().is_empty(),
        unpushed,
    })
}

/// What `git -C dir args` prints, if it succeeds in time.
pub async fn git(env: &[(String, String)], dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(GIT_TIMEOUT, output).await.ok()?.ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env() -> Vec<(String, String)> {
        [
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.com"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.com"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec()
    }

    async fn run(cwd: &Path, args: &[&str]) {
        assert!(git(&env(), cwd, args).await.is_some(), "git {args:?}");
    }

    /// A complete report's checkouts, as path, uncommitted and unpushed.
    fn summary(report: &Report) -> Vec<(&str, bool, u32)> {
        assert!(report.complete, "{report:?}");
        report
            .checkouts
            .iter()
            .map(|c| (c.path.as_str(), c.uncommitted, c.unpushed))
            .collect()
    }

    #[tokio::test]
    async fn reports_uncommitted_changes_and_commits_no_remote_has() {
        let root = scratch("checkouts");
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-b", "main"]).await;
        std::fs::write(origin.join("file"), "one\n").unwrap();
        run(&origin, &["add", "."]).await;
        run(&origin, &["commit", "-m", "first"]).await;

        let workdir = root.join("workspace");
        std::fs::create_dir_all(workdir.join("tmp")).unwrap();
        run(
            &root,
            &[
                "clone",
                origin.to_str().unwrap(),
                workdir.join("repo").to_str().unwrap(),
            ],
        )
        .await;
        // A scratch clone further down isn't reported.
        run(
            &root,
            &[
                "clone",
                origin.to_str().unwrap(),
                workdir.join("tmp/scratch").to_str().unwrap(),
            ],
        )
        .await;
        std::fs::write(workdir.join("tmp/scratch/file"), "scratch\n").unwrap();
        let repo = workdir.join("repo");
        let env = env();
        let report = || report(&env, &workdir);
        assert_eq!(summary(&report().await), [("repo", false, 0)]);
        assert!(report().await.checkouts[0].head.is_some());

        std::fs::write(repo.join("new"), "untracked\n").unwrap();
        assert_eq!(summary(&report().await), [("repo", true, 0)]);
        run(&repo, &["checkout", "-b", "sloppod/x"]).await;
        run(&repo, &["add", "."]).await;
        run(&repo, &["commit", "-m", "two"]).await;
        assert_eq!(summary(&report().await), [("repo", false, 1)]);

        // A worktree elsewhere in the workspace, with its own work.
        let tree = workdir.join("wt/other");
        run(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "other",
                tree.to_str().unwrap(),
                "origin/main",
            ],
        )
        .await;
        std::fs::write(tree.join("file"), "changed\n").unwrap();
        assert_eq!(
            summary(&report().await),
            [("repo", false, 1), ("wt/other", true, 0)]
        );

        // Pushed, it's on a remote-tracking branch.
        run(&repo, &["push", "origin", "sloppod/x"]).await;
        run(&tree, &["checkout", "--", "file"]).await;
        assert_eq!(
            summary(&report().await),
            [("repo", false, 0), ("wt/other", false, 0)]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_checkout_git_cannot_read_makes_the_report_incomplete() {
        let root = scratch("checkouts-broken");
        let workdir = root.join("workspace");
        let repo = workdir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-b", "main"]).await;
        std::fs::write(repo.join("file"), "one\n").unwrap();
        run(&repo, &["add", "."]).await;
        run(&repo, &["commit", "-m", "first"]).await;
        let complete = report(&env(), &workdir).await;
        assert!(complete.complete);
        assert_eq!(complete.checkouts.len(), 1);

        // Its index is garbage: git can't say what's changed, so nothing is known, rather than "clean".
        std::fs::write(repo.join(".git/index"), "not an index").unwrap();
        let broken = report(&env(), &workdir).await;
        assert!(!broken.complete, "{broken:?}");
        assert!(broken.checkouts.is_empty());

        // A `.git` that isn't a repository can't list its worktrees either.
        std::fs::write(repo.join(".git/index"), "").unwrap();
        let other = workdir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(".git"), "gitdir: /nowhere\n").unwrap();
        assert!(!report(&env(), &workdir).await.complete);
        let _ = std::fs::remove_dir_all(&root);
    }
}
