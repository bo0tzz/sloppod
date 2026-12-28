//! What of the session's work is only in its workspace (ADR 25): changes not committed, commits not on any remote (on
//! a checkout's HEAD, or on a local branch no worktree has checked out), and stashes. Archiving a session removes its
//! volume, so the runtime holds back one whose checkouts have such work, and nudges the agent to push it when a turn
//! ends with some.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use sloppod_protocol::link::{Checkout, FromSupervisor};
use tokio::process::Command;

/// Where in the workspace the other repositories a session was given are cloned, as `<owner>/<name>`, after their host
/// when they aren't on GitHub.
const REPOS: &str = "repos";
/// Where a session without a repository works, cloning what it works on there.
const WORK: &str = "work";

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
    let taken_at = crate::epoch_ms();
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

/// The state of each of the session's repositories (directly under `workdir`, at `repos/<owner>/<name>` or
/// `repos/<host>/<owner>/<name>`, and directly under `work`), and of each of their worktrees, wherever they are. Clones
/// elsewhere (scratch clones in `tmp`, say) aren't the session's work.
pub async fn report(env: &[(String, String)], workdir: &Path) -> Report {
    let Some((trees, mut complete)) = trees(env, workdir).await else {
        return Report::default();
    };
    let mut checkouts = Vec::new();
    for (tree, main) in trees {
        let Some(mut checkout) = state(env, workdir, &tree).await else {
            complete = false;
            continue;
        };
        // Branches and the stash are the repository's, shared by its worktrees: reported once, with its main one.
        if main {
            match (branches(env, &tree).await, stashes(env, &tree).await) {
                (Some(branches), Some(stashes)) => {
                    checkout.branches = branches;
                    checkout.stashes = stashes;
                }
                _ => complete = false,
            }
        }
        checkouts.push(checkout);
    }
    Report {
        checkouts,
        complete,
    }
}

/// The session's checkouts: each of its repositories (as `report` says) and each of their worktrees, wherever they are,
/// each with whether it's its repository's main worktree, and whether all of them could be listed. `None` when
/// `workdir` can't be read.
pub async fn trees(
    env: &[(String, String)],
    workdir: &Path,
) -> Option<(BTreeMap<PathBuf, bool>, bool)> {
    let mut repos = children(workdir).ok()?;
    let mut complete = true;
    // Other repositories the session was given are cloned at `repos/<owner>/<name>`, or `repos/<host>/<owner>/<name>` off
    // GitHub, whose owners' names have no dot (older workspaces have some at `repos/<name>`), and a session without a
    // repository clones into `work`. Either may be missing; one that can't be read may hide work, so the report isn't
    // complete.
    let mut below = |dir: &Path| match children(dir) {
        Ok(found) => found,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Vec::new(),
        Err(_) => {
            complete = false;
            Vec::new()
        }
    };
    let given = below(&workdir.join(REPOS));
    for owner in &given {
        if !owner.is_dir() || owner.join(".git").exists() {
            continue;
        }
        let inside = below(owner);
        if owner
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains('.'))
        {
            for owner in inside
                .iter()
                .filter(|dir| dir.is_dir() && !dir.join(".git").exists())
            {
                repos.extend(below(owner));
            }
        }
        repos.extend(inside);
    }
    repos.extend(given);
    repos.extend(below(&workdir.join(WORK)));
    repos.retain(|path| path.join(".git").exists());
    repos.sort();
    // A worktree directly under `workdir` is listed by its repository too.
    let mut trees = BTreeMap::new();
    for repo in repos {
        match worktrees(env, &repo).await {
            Some(listed) => trees.extend(listed),
            None => complete = false,
        }
    }
    Some((trees, complete))
}

/// The entries of `dir`.
fn children(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    std::fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect()
}

/// The repository's worktrees, each with whether it's the main one (which git lists first); `None` when git can't
/// list them.
async fn worktrees(env: &[(String, String)], repo: &Path) -> Option<Vec<(PathBuf, bool)>> {
    let list = git(env, repo, &["worktree", "list", "--porcelain"]).await?;
    Some(
        list.lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .enumerate()
            .map(|(i, path)| (PathBuf::from(path), i == 0))
            .filter(|(path, _)| path.exists())
            .collect(),
    )
}

/// The repository's local branches that no worktree has checked out and that have commits on no remote-tracking
/// branch, such as one an agent committed on and switched away from; a checked-out one counts as its worktree's HEAD.
async fn branches(env: &[(String, String)], tree: &Path) -> Option<Vec<String>> {
    let refs = git(
        env,
        tree,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(refname:short)%00%(worktreepath)",
            "refs/heads",
        ],
    )
    .await?;
    let mut found = Vec::new();
    for line in refs.lines() {
        let mut fields = line.split('\0');
        let (Some(full), Some(short)) = (fields.next(), fields.next()) else {
            continue;
        };
        // A worktree removed without `git worktree remove` is still listed, but isn't reported: its branch counts here.
        if fields
            .next()
            .is_some_and(|worktree| !worktree.is_empty() && Path::new(worktree).exists())
        {
            continue;
        }
        let count: u32 = git(
            env,
            tree,
            &["rev-list", "--count", full, "--not", "--remotes"],
        )
        .await?
        .trim()
        .parse()
        .ok()?;
        if count > 0 {
            found.push(short.to_owned());
        }
    }
    Some(found)
}

/// How many entries the repository's stash has.
async fn stashes(env: &[(String, String)], tree: &Path) -> Option<u32> {
    let list = git(env, tree, &["stash", "list", "--format=%H"]).await?;
    Some(list.lines().filter(|line| !line.is_empty()).count() as u32)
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
        branches: Vec::new(),
        stashes: 0,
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
    async fn reports_clones_of_other_repositories_and_in_work_but_not_in_tmp() {
        let root = scratch("checkouts-repos");
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-b", "main"]).await;
        std::fs::write(origin.join("file"), "one\n").unwrap();
        run(&origin, &["add", "."]).await;
        run(&origin, &["commit", "-m", "first"]).await;

        let workdir = root.join("workspace");
        std::fs::create_dir_all(&workdir).unwrap();
        for path in [
            "repos/o/r",
            "repos/git.example.com/o/r",
            "repos/flat",
            "work/w",
            "tmp/scratch",
        ] {
            let dest = workdir.join(path);
            run(
                &root,
                &["clone", origin.to_str().unwrap(), dest.to_str().unwrap()],
            )
            .await;
            std::fs::write(dest.join("file"), format!("{path}\n")).unwrap();
            run(&dest, &["commit", "-am", "only here"]).await;
        }
        let env = env();
        assert_eq!(
            summary(&report(&env, &workdir).await),
            [
                ("repos/flat", false, 1),
                ("repos/git.example.com/o/r", false, 1),
                ("repos/o/r", false, 1),
                ("work/w", false, 1)
            ]
        );

        // An owner's directory that can't be read may hide work (unless the tests run as root, who reads it anyway).
        use std::os::unix::fs::PermissionsExt;
        let owner = workdir.join("repos/o");
        std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&owner).is_err() {
            assert!(!report(&env, &workdir).await.complete);
        }
        std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reports_branches_not_checked_out_and_stashes_with_the_main_worktree() {
        let root = scratch("checkouts-side");
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-b", "main"]).await;
        std::fs::write(origin.join("file"), "one\n").unwrap();
        run(&origin, &["add", "."]).await;
        run(&origin, &["commit", "-m", "first"]).await;
        let workdir = root.join("workspace");
        std::fs::create_dir_all(&workdir).unwrap();
        let repo = workdir.join("repo");
        run(
            &root,
            &["clone", origin.to_str().unwrap(), repo.to_str().unwrap()],
        )
        .await;
        let env = env();
        let side = || async {
            let report = report(&env, &workdir).await;
            assert!(report.complete, "{report:?}");
            report
                .checkouts
                .iter()
                .map(|c| (c.path.clone(), c.unpushed, c.branches.clone(), c.stashes))
                .collect::<Vec<_>>()
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(side().await, [("repo".to_owned(), 0, none.clone(), 0)]);

        // Committed on a branch, then switched away: HEAD is clean, the branch isn't.
        run(&repo, &["checkout", "-b", "side"]).await;
        std::fs::write(repo.join("file"), "two\n").unwrap();
        run(&repo, &["commit", "-am", "two"]).await;
        run(&repo, &["checkout", "main"]).await;
        let report = report(&env, &workdir).await;
        assert!(report.checkouts[0].has_unpushed_work());
        assert_eq!(
            side().await,
            [("repo".to_owned(), 0, vec!["side".to_owned()], 0)]
        );

        // A change stashed leaves the checkout clean.
        std::fs::write(repo.join("file"), "three\n").unwrap();
        run(&repo, &["stash"]).await;
        assert_eq!(
            side().await,
            [("repo".to_owned(), 0, vec!["side".to_owned()], 1)]
        );

        // Checked out in a worktree, the branch is that worktree's HEAD; branches and stash aren't repeated there.
        let tree = workdir.join("wt");
        run(&repo, &["worktree", "add", tree.to_str().unwrap(), "side"]).await;
        assert_eq!(
            side().await,
            [
                ("repo".to_owned(), 0, none.clone(), 1),
                ("wt".to_owned(), 1, none.clone(), 0)
            ]
        );

        // A worktree deleted without `git worktree remove` is still registered: its branch is the only copy left.
        let gone = workdir.join("gone");
        run(
            &repo,
            &["worktree", "add", "-b", "lost", gone.to_str().unwrap()],
        )
        .await;
        std::fs::write(gone.join("file"), "lost\n").unwrap();
        run(&gone, &["commit", "-am", "lost"]).await;
        std::fs::remove_dir_all(&gone).unwrap();
        assert_eq!(
            side().await,
            [
                ("repo".to_owned(), 0, vec!["lost".to_owned()], 1),
                ("wt".to_owned(), 1, none.clone(), 0)
            ]
        );
        run(&repo, &["worktree", "prune"]).await;
        run(&repo, &["branch", "-D", "lost"]).await;

        // Pushed and dropped, nothing is left.
        run(&tree, &["push", "origin", "side"]).await;
        run(&repo, &["stash", "drop"]).await;
        assert_eq!(
            side().await,
            [
                ("repo".to_owned(), 0, none.clone(), 0),
                ("wt".to_owned(), 0, none, 0)
            ]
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
