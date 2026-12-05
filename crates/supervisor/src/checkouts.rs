//! What of the session's work is only in its workspace (ADR 25): changes not committed, and commits not on any remote.
//! Archiving a session removes its volume, so the runtime holds back one whose checkouts have such work, and nudges
//! the agent to push it when a turn ends with some.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use sloppod_protocol::link::Checkout;
use tokio::process::Command;

/// How long one git command may take; a checkout that doesn't answer in time is left out.
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// The state of each repository directly under `workdir`, and of each of its worktrees, wherever they are. Clones
/// further down (scratch clones in `tmp`, say) aren't the session's work.
pub async fn report(env: &[(String, String)], workdir: &Path) -> Vec<Checkout> {
    let Ok(entries) = std::fs::read_dir(workdir) else {
        return Vec::new();
    };
    let mut repos: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join(".git").exists())
        .collect();
    repos.sort();
    // A worktree directly under `workdir` is listed by its repository too.
    let mut trees = BTreeSet::new();
    for repo in repos {
        trees.extend(worktrees(env, &repo).await);
    }
    let mut checkouts = Vec::new();
    for tree in trees {
        if let Some(checkout) = state(env, workdir, &tree).await {
            checkouts.push(checkout);
        }
    }
    checkouts
}

/// The repository's worktrees, its main one included.
async fn worktrees(env: &[(String, String)], repo: &Path) -> Vec<PathBuf> {
    let Some(list) = git(env, repo, &["worktree", "list", "--porcelain"]).await else {
        return Vec::new();
    };
    list.lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .collect()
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
async fn git(env: &[(String, String)], dir: &Path, args: &[&str]) -> Option<String> {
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

    fn summary(checkouts: &[Checkout]) -> Vec<(&str, bool, u32)> {
        checkouts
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
        assert!(report().await[0].head.is_some());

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
}
