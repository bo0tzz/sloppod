//! Who the session's commits are by (ADR 29), as git config: the default identity, and the identity of each
//! repository the session acts on as someone else. A checkout takes the identity of the repository it pushes to.
//! The supervisor finds that for each checkout as the identities change and every [`RESOLVE_EVERY`], and names it by
//! the checkout's git directory. Until it has, e.g. in a checkout cloned since, the identity is of whichever of
//! those repositories the checkout has as a remote, which is right unless it has more than one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use sloppod_contracts::forge::{GITHUB_HOST, RepoName};
use sloppod_protocol::link::{GitIdentities, GitIdentity, RepoIdentity};
use tokio::sync::watch;

use crate::checkouts;

/// Where the config goes, in the workspace.
pub const DIR: &str = ".sloppod/git";
const MAIN: &str = "identity.gitconfig";
const DEFAULT: &str = "default.gitconfig";

/// How often the checkouts' push destinations are looked at again.
pub const RESOLVE_EVERY: Duration = Duration::from_secs(20);

/// The file git's config includes, for the agent's environment.
pub fn main_file(workdir: &Path) -> PathBuf {
    workdir.join(DIR).join(MAIN)
}

/// A checkout, by its git directory, and the URL it pushes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub git_dir: PathBuf,
    pub url: String,
}

/// Keeps the config up to date with the identities it's given and the checkouts' destinations, until it's stopped or
/// dropped.
pub struct Keeper {
    tx: watch::Sender<GitIdentities>,
    task: tokio::task::JoinHandle<()>,
}

impl Keeper {
    pub fn set(&self, identities: GitIdentities) {
        self.tx.send_replace(identities);
    }

    /// Stops it once a write in progress is done, so nothing it writes comes after this.
    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn keep(workdir: PathBuf, env: Vec<(String, String)>, identities: GitIdentities) -> Keeper {
    let (tx, mut rx) = watch::channel(identities);
    let task = tokio::spawn(async move {
        let dir = workdir.join(DIR);
        let mut every =
            tokio::time::interval_at(tokio::time::Instant::now() + RESOLVE_EVERY, RESOLVE_EVERY);
        loop {
            let identities = rx.borrow_and_update().clone();
            let destinations = resolve(&env, &workdir).await;
            if let Err(e) = write(&dir, &identities, &destinations) {
                tracing::warn!(error = %e, "writing who commits are by");
            }
            tokio::select! {
                changed = rx.changed() => if changed.is_err() { break },
                _ = every.tick() => {}
            }
        }
    });
    Keeper { tx, task }
}

/// Writes the config the agent is launched with, once the checkouts are in place: with their destinations, so a
/// checkout with more than one repository as a remote, such as a fork, names the identity of the one it pushes to
/// from the start.
pub async fn write_for_launch(
    workdir: &Path,
    env: &[(String, String)],
    identities: &GitIdentities,
) -> anyhow::Result<()> {
    let destinations = resolve(env, workdir).await;
    write(&workdir.join(DIR), identities, &destinations)
}

/// Where each of the session's checkouts pushes: the URL of the remote git pushes its branch to, or `origin`.
pub async fn resolve(env: &[(String, String)], workdir: &Path) -> Vec<Destination> {
    let trees = checkouts::trees(env, workdir)
        .await
        .map(|(found, _)| found.into_keys().collect::<Vec<_>>())
        .unwrap_or_default();
    let mut destinations = Vec::new();
    for tree in trees {
        if let Some(destination) = destination(env, &tree).await {
            destinations.push(destination);
        }
    }
    destinations
}

async fn destination(env: &[(String, String)], tree: &Path) -> Option<Destination> {
    let config = |key: String| async move {
        checkouts::git(env, tree, &["config", "--get", &key])
            .await
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && v != ".")
    };
    let branch = checkouts::git(env, tree, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty());
    let mut remote = None;
    if let Some(branch) = &branch {
        remote = config(format!("branch.{branch}.pushRemote")).await;
    }
    if remote.is_none() {
        remote = config("remote.pushDefault".to_owned()).await;
    }
    if remote.is_none()
        && let Some(branch) = &branch
    {
        remote = config(format!("branch.{branch}.remote")).await;
    }
    let remote = remote.unwrap_or_else(|| "origin".to_owned());
    let url = checkouts::git(env, tree, &["remote", "get-url", "--push", &remote]).await?;
    let git_dir = checkouts::git(env, tree, &["rev-parse", "--absolute-git-dir"]).await?;
    Some(Destination {
        git_dir: PathBuf::from(git_dir.trim()),
        url: url.trim().to_owned(),
    })
}

/// Writes the config into `dir`, replacing what was there and leaving what's unchanged alone. The main file goes
/// last, so git never reads it naming a file that isn't written yet.
pub fn write(
    dir: &Path,
    identities: &GitIdentities,
    destinations: &[Destination],
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let (main, files) = render(dir, identities, destinations);
    let mut written = vec![MAIN.to_owned()];
    for (path, content) in &files {
        replace(path, content)?;
        written.extend(path.file_name().map(|n| n.to_string_lossy().into_owned()));
    }
    replace(&dir.join(MAIN), &main)?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".gitconfig") && !written.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn replace(path: &Path, content: &str) -> anyhow::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// The main file's content, and each identity's file with its content. A repository whose name isn't a plain
/// `owner/name`, after its host off GitHub, or a git directory with what a glob or git's config syntax would read, is left out.
fn render(
    dir: &Path,
    identities: &GitIdentities,
    destinations: &[Destination],
) -> (String, Vec<(PathBuf, String)>) {
    let mut main = user_section(identities.default.as_ref());
    let default = dir.join(DEFAULT);
    let mut files = vec![(default.clone(), user_section(identities.default.as_ref()))];
    let repos: Vec<&RepoIdentity> = identities
        .repos
        .iter()
        .filter(|r| {
            let plain = split(&r.repo).is_some();
            if !plain {
                tracing::warn!(repo = %r.repo, "not naming commits for a repository with that name");
            }
            plain
        })
        .collect();
    let mut paths = Vec::new();
    for (i, repo) in repos.iter().enumerate() {
        let path = dir.join(format!("repo-{i}.gitconfig"));
        let (host, name) = split(&repo.repo).unwrap_or((GITHUB_HOST, &repo.repo));
        let pattern = case_insensitive(name);
        for url in [
            format!("https://{host}/{pattern}"),
            format!("https://{host}/{pattern}.git"),
        ] {
            main.push_str(&format!(
                "[includeIf \"hasconfig:remote.*.url:{url}\"]\n\tpath = {}\n",
                path.display()
            ));
        }
        files.push((path.clone(), user_section(Some(&repo.identity))));
        paths.push(path);
    }
    // After the remotes' sections, so a checkout's destination decides over any other remote it has.
    for destination in destinations {
        let git_dir = destination.git_dir.to_string_lossy();
        if git_dir
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\' | '*' | '?' | '[' | ']' | '{' | '}'))
        {
            continue;
        }
        let path = repo_at(&destination.url)
            .and_then(|name| {
                repos
                    .iter()
                    .position(|r| r.repo.eq_ignore_ascii_case(&name))
            })
            .map_or(&default, |i| &paths[i]);
        main.push_str(&format!(
            "[includeIf \"gitdir:{git_dir}\"]\n\tpath = {}\n",
            path.display()
        ));
    }
    (main, files)
}

/// A repository's name from its HTTPS URL: `owner/name` on GitHub, after its host elsewhere.
fn repo_at(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let (authority, path) = rest.split_once('/')?;
    let host = authority.rsplit('@').next()?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.eq_ignore_ascii_case(GITHUB_HOST) {
        return is_plain_repo(path).then(|| path.to_owned());
    }
    let repo = format!("{host}/{path}");
    RepoName::parse(&repo)?.host?;
    Some(repo)
}

/// A repository's host and its `owner/name` there, when its name is one that's safe in git's config.
fn split(repo: &str) -> Option<(&str, &str)> {
    match RepoName::parse(repo) {
        Some(RepoName {
            host: Some(host),
            path,
        }) => Some((host, path)),
        _ => is_plain_repo(repo).then_some((GITHUB_HOST, repo)),
    }
}

fn user_section(identity: Option<&GitIdentity>) -> String {
    // Empty rather than absent, so it overrides a repository's identity included before it, and git refuses to commit.
    let Some(identity) = identity else {
        return "[user]\n\tname = \"\"\n\temail = \"\"\n".to_owned();
    };
    format!(
        "[user]\n\tname = {}\n\temail = {}\n",
        quoted(&identity.name),
        quoted(&identity.email)
    )
}

/// A config value in quotes, with what git escapes escaped and control characters dropped.
fn quoted(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars().filter(|c| !c.is_control()) {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn is_plain_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let plain = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    };
    plain(parts.next()) && plain(parts.next()) && parts.next().is_none()
}

/// A glob matching `repo` in any case, as GitHub matches names.
fn case_insensitive(repo: &str) -> String {
    repo.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
            } else {
                c.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(name: &str) -> GitIdentity {
        GitIdentity {
            name: name.to_owned(),
            email: format!("1+{name}@users.noreply.github.com"),
        }
    }

    fn repo(repo: &str, name: &str) -> RepoIdentity {
        RepoIdentity {
            repo: repo.to_owned(),
            identity: identity(name),
        }
    }

    fn identities() -> GitIdentities {
        GitIdentities {
            default: Some(identity("app[bot]")),
            repos: vec![
                repo("Ada/Mine", "ada"),
                repo("../x\"]\n[core]", "evil"),
                repo("bea/second", "bea"),
            ],
        }
    }

    #[test]
    fn without_a_default_only_the_repositories_name_anyone() {
        let dir = Path::new("/w/.sloppod/git");
        let identities = GitIdentities {
            default: None,
            repos: vec![repo("ada/mine", "ada")],
        };
        let (main, files) = render(dir, &identities, &[]);
        let empty = "[user]\n\tname = \"\"\n\temail = \"\"\n";
        assert!(main.starts_with(empty), "{main}");
        assert_eq!(files[0], (dir.join("default.gitconfig"), empty.to_owned()));
        assert!(files[1].1.contains("name = \"ada\""), "{:?}", files[1]);
    }

    #[test]
    fn names_the_default_and_includes_each_repository_by_its_remote_then_by_destination() {
        let dir = Path::new("/w/.sloppod/git");
        let destinations = [
            Destination {
                git_dir: "/w/repo/.git".into(),
                url: "https://github.com/ADA/mine.git".into(),
            },
            Destination {
                git_dir: "/w/fork/.git".into(),
                url: "https://github.com/fork/project".into(),
            },
            Destination {
                git_dir: "/w/odd*/.git".into(),
                url: "https://github.com/ada/mine".into(),
            },
        ];
        let (main, files) = render(dir, &identities(), &destinations);
        assert_eq!(
            main,
            "[user]\n\tname = \"app[bot]\"\n\temail = \"1+app[bot]@users.noreply.github.com\"\n\
             [includeIf \"hasconfig:remote.*.url:https://github.com/[aA][dD][aA]/[mM][iI][nN][eE]\"]\n\
             \tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"hasconfig:remote.*.url:https://github.com/[aA][dD][aA]/[mM][iI][nN][eE].git\"]\n\
             \tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"hasconfig:remote.*.url:https://github.com/[bB][eE][aA]/[sS][eE][cC][oO][nN][dD]\"]\n\
             \tpath = /w/.sloppod/git/repo-1.gitconfig\n\
             [includeIf \"hasconfig:remote.*.url:https://github.com/[bB][eE][aA]/[sS][eE][cC][oO][nN][dD].git\"]\n\
             \tpath = /w/.sloppod/git/repo-1.gitconfig\n\
             [includeIf \"gitdir:/w/repo/.git\"]\n\tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"gitdir:/w/fork/.git\"]\n\tpath = /w/.sloppod/git/default.gitconfig\n"
        );
        let names: Vec<_> = files.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(
            names,
            [
                dir.join("default.gitconfig"),
                dir.join("repo-0.gitconfig"),
                dir.join("repo-1.gitconfig")
            ]
        );
        assert_eq!(
            files[1].1,
            "[user]\n\tname = \"ada\"\n\temail = \"1+ada@users.noreply.github.com\"\n"
        );
    }

    #[test]
    fn reads_a_repository_from_its_url() {
        assert_eq!(
            repo_at("https://github.com/o/r.git").as_deref(),
            Some("o/r")
        );
        assert_eq!(
            repo_at("https://x-access-token@GitHub.com/o/r/").as_deref(),
            Some("o/r")
        );
        assert_eq!(
            repo_at("https://bot:x@Git.Example.com/o/r.git").as_deref(),
            Some("Git.Example.com/o/r")
        );
        assert_eq!(repo_at("http://git.example.com/o/r"), None);
        assert_eq!(repo_at("https://git.example.com:8443/o/r"), None);
        assert_eq!(repo_at("https://git.example.com/o/r/src"), None);
        assert_eq!(repo_at("git@github.com:o/r.git"), None);
        assert_eq!(repo_at("https://github.com/o/r/tree/main"), None);
    }

    #[test]
    fn a_repository_on_a_forgejo_is_named_by_its_own_hosts_url_only() {
        let dir = Path::new("/w/.sloppod/git");
        let identities = GitIdentities {
            default: Some(identity("app[bot]")),
            repos: vec![repo("git.example.com/a/b", "helper")],
        };
        let checkout = |git_dir: &str, url: &str| Destination {
            git_dir: git_dir.into(),
            url: url.into(),
        };
        let destinations = [
            checkout("/w/hosted/.git", "https://git.example.com/A/b.git"),
            checkout("/w/github/.git", "https://github.com/a/b.git"),
            checkout("/w/other/.git", "https://git.other.com/a/b.git"),
        ];
        let (main, files) = render(dir, &identities, &destinations);
        assert_eq!(
            main,
            "[user]\n\tname = \"app[bot]\"\n\temail = \"1+app[bot]@users.noreply.github.com\"\n\
             [includeIf \"hasconfig:remote.*.url:https://git.example.com/[aA]/[bB]\"]\n\
             \tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"hasconfig:remote.*.url:https://git.example.com/[aA]/[bB].git\"]\n\
             \tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"gitdir:/w/hosted/.git\"]\n\tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"gitdir:/w/github/.git\"]\n\tpath = /w/.sloppod/git/default.gitconfig\n\
             [includeIf \"gitdir:/w/other/.git\"]\n\tpath = /w/.sloppod/git/default.gitconfig\n"
        );
        assert!(files[1].1.contains("name = \"helper\""), "{:?}", files[1]);
    }

    #[test]
    fn values_are_quoted() {
        assert_eq!(quoted("a \"b\" \\ c\nd"), "\"a \\\"b\\\" \\\\ cd\"");
    }

    fn env(include: &Path) -> Vec<(String, String)> {
        [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "include.path"),
            ("GIT_CONFIG_VALUE_0", include.to_str().unwrap()),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec()
    }

    fn git(cwd: &Path, args: &[&str], include: &Path) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .envs(env(include))
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[tokio::test]
    async fn without_a_default_a_fork_of_a_token_repository_names_no_one() {
        let root = std::env::temp_dir().join(format!("git-no-default-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join(DIR);
        let include = dir.join(MAIN);
        let identities = GitIdentities {
            default: None,
            repos: vec![repo("ada/mine", "ada")],
        };
        let checkout = |name: &str, remotes: &[(&str, &str)]| {
            let repo = root.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q"], &include);
            for (remote, url) in remotes {
                git(&repo, &["remote", "add", remote, url], &include);
            }
            repo
        };
        let mine = checkout("mine", &[("origin", "https://github.com/ada/mine.git")]);
        let fork = checkout(
            "fork",
            &[
                ("origin", "https://github.com/fork/project.git"),
                ("upstream", "https://github.com/ada/mine.git"),
            ],
        );
        // As the agent is launched, before the keeper's first look at the checkouts.
        write_for_launch(&root, &env(&include), &identities)
            .await
            .unwrap();
        let commits = |repo: &Path| {
            std::process::Command::new("git")
                .args(["commit", "-q", "--allow-empty", "-m", "x"])
                .current_dir(repo)
                .envs(env(&include))
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_AUTHOR_EMAIL")
                .env_remove("GIT_COMMITTER_NAME")
                .env_remove("GIT_COMMITTER_EMAIL")
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(commits(&mine));
        assert_eq!(
            git(&mine, &["log", "-1", "--format=%an"], &include),
            "ada\n"
        );
        // The upstream's identity would apply by its remote; the fork it pushes to has none.
        assert!(!commits(&fork));

        // With a default, the fork's commits name it from the start.
        let with_default = GitIdentities {
            default: Some(identity("app[bot]")),
            ..identities
        };
        write_for_launch(&root, &env(&include), &with_default)
            .await
            .unwrap();
        assert!(commits(&fork));
        assert_eq!(
            git(&fork, &["log", "-1", "--format=%an"], &include),
            "app[bot]\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_commit_names_the_identity_of_the_repository_it_goes_to() {
        let root = std::env::temp_dir().join(format!("git-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join(DIR);
        let include = dir.join(MAIN);
        write(&dir, &identities(), &[]).unwrap();
        let checkout = |name: &str, remotes: &[(&str, &str)]| {
            let repo = root.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q"], &include);
            for (remote, url) in remotes {
                git(&repo, &["remote", "add", remote, url], &include);
            }
            repo
        };
        let author = |repo: &Path| {
            git(
                repo,
                &["commit", "-q", "--allow-empty", "-m", "x"],
                &include,
            );
            git(repo, &["log", "-1", "--format=%an <%ae> %cn"], &include)
        };
        let ada = "ada <1+ada@users.noreply.github.com> ada\n";
        let bea = "bea <1+bea@users.noreply.github.com> bea\n";
        let bot = "app[bot] <1+app[bot]@users.noreply.github.com> app[bot]\n";

        let mine = checkout("mine", &[("origin", "https://github.com/ada/mine.git")]);
        let bare = checkout("bare", &[("origin", "https://github.com/ADA/Mine")]);
        let other = checkout(
            "other",
            &[("origin", "https://github.com/ada/mine-not.git")],
        );
        // A fork the App pushes to, of a repository acted on with a token.
        let fork = checkout(
            "fork",
            &[
                ("origin", "https://github.com/fork/project.git"),
                ("upstream", "https://github.com/ada/mine.git"),
            ],
        );
        // Two repositories acted on with tokens.
        let both = checkout(
            "both",
            &[
                ("origin", "https://github.com/ada/mine.git"),
                ("upstream", "https://github.com/bea/second.git"),
            ],
        );
        let pushes_upstream = checkout(
            "pushes-upstream",
            &[
                ("origin", "https://github.com/ada/mine.git"),
                ("upstream", "https://github.com/bea/second.git"),
            ],
        );
        git(
            &pushes_upstream,
            &["config", "remote.pushDefault", "upstream"],
            &include,
        );
        // Before the destinations are known, a remote decides.
        assert_eq!(author(&mine), ada);
        assert_eq!(author(&bare), ada);
        assert_eq!(author(&other), bot);
        assert_eq!(author(&fork), ada);

        let destinations = resolve(&env(&include), &root).await;
        assert_eq!(destinations.len(), 6, "{destinations:?}");
        write(&dir, &identities(), &destinations).unwrap();
        assert_eq!(author(&mine), ada);
        assert_eq!(author(&other), bot);
        assert_eq!(author(&fork), bot);
        assert_eq!(author(&both), ada);
        assert_eq!(author(&pushes_upstream), bea);
        // A branch pushed elsewhere follows it.
        git(
            &fork,
            &[
                "config",
                &format!("branch.{}.pushRemote", "master"),
                "upstream",
            ],
            &include,
        );
        git(&fork, &["checkout", "-q", "-B", "master"], &include);
        write(&dir, &identities(), &resolve(&env(&include), &root).await).unwrap();
        assert_eq!(author(&fork), ada);

        // Rewritten without the repositories: commits are the default's again, and their files are gone.
        let none = GitIdentities {
            default: Some(identity("app[bot]")),
            repos: Vec::new(),
        };
        write(&dir, &none, &resolve(&env(&include), &root).await).unwrap();
        assert!(!dir.join("repo-0.gitconfig").exists());
        assert_eq!(author(&mine), bot);
        assert_eq!(author(&pushes_upstream), bot);
        let _ = std::fs::remove_dir_all(&root);
    }
}
