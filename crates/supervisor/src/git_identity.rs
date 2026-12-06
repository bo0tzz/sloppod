//! Who the session's commits are by (ADR 29), as git config: the default identity, and for each repository the
//! session acts on as someone else, a section git includes in a checkout with that repository as a remote.

use std::path::{Path, PathBuf};

use anyhow::Context;
use sloppod_protocol::link::{GitIdentities, GitIdentity};

/// Where the config goes, in the workspace.
pub const DIR: &str = ".sloppod/git";
const MAIN: &str = "identity.gitconfig";

/// The file git's config includes, for the agent's environment.
pub fn main_file(workdir: &Path) -> PathBuf {
    workdir.join(DIR).join(MAIN)
}

/// Writes the identities' config into `dir`, replacing what was there. The main file goes last, so git never reads
/// it naming a file that isn't written yet.
pub fn write(dir: &Path, identities: &GitIdentities) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let (main, repos) = render(dir, identities);
    let mut written = vec![MAIN.to_owned()];
    for (path, content) in &repos {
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
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// The main file's content, and each repository's file with its content. A repository whose name isn't a plain
/// `owner/name` is left out, so nothing in it can reach git's config syntax.
fn render(dir: &Path, identities: &GitIdentities) -> (String, Vec<(PathBuf, String)>) {
    let mut main = user_section(&identities.default);
    let mut files = Vec::new();
    for (i, repo) in identities
        .repos
        .iter()
        .filter(|r| {
            let plain = is_plain_repo(&r.repo);
            if !plain {
                tracing::warn!(repo = %r.repo, "not naming commits for a repository with that name");
            }
            plain
        })
        .enumerate()
    {
        let path = dir.join(format!("repo-{i}.gitconfig"));
        let pattern = case_insensitive(&repo.repo);
        for url in [
            format!("https://github.com/{pattern}"),
            format!("https://github.com/{pattern}.git"),
        ] {
            main.push_str(&format!(
                "[includeIf \"hasconfig:remote.*.url:{url}\"]\n\tpath = {}\n",
                path.display()
            ));
        }
        files.push((path, user_section(&repo.identity)));
    }
    (main, files)
}

fn user_section(identity: &GitIdentity) -> String {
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
    use sloppod_protocol::link::RepoIdentity;

    fn identity(name: &str) -> GitIdentity {
        GitIdentity {
            name: name.to_owned(),
            email: format!("1+{name}@users.noreply.github.com"),
        }
    }

    fn identities() -> GitIdentities {
        GitIdentities {
            default: identity("app[bot]"),
            repos: vec![
                RepoIdentity {
                    repo: "Ada/Mine".to_owned(),
                    identity: identity("ada"),
                },
                RepoIdentity {
                    repo: "../x\"]\n[core]".to_owned(),
                    identity: identity("evil"),
                },
            ],
        }
    }

    #[test]
    fn names_the_default_and_includes_each_repository_by_its_remote() {
        let dir = Path::new("/w/.sloppod/git");
        let (main, files) = render(dir, &identities());
        assert_eq!(
            main,
            "[user]\n\tname = \"app[bot]\"\n\temail = \"1+app[bot]@users.noreply.github.com\"\n\
             [includeIf \"hasconfig:remote.*.url:https://github.com/[aA][dD][aA]/[mM][iI][nN][eE]\"]\n\
             \tpath = /w/.sloppod/git/repo-0.gitconfig\n\
             [includeIf \"hasconfig:remote.*.url:https://github.com/[aA][dD][aA]/[mM][iI][nN][eE].git\"]\n\
             \tpath = /w/.sloppod/git/repo-0.gitconfig\n"
        );
        assert_eq!(
            files,
            [(
                dir.join("repo-0.gitconfig"),
                "[user]\n\tname = \"ada\"\n\temail = \"1+ada@users.noreply.github.com\"\n"
                    .to_owned()
            )]
        );
    }

    #[test]
    fn values_are_quoted() {
        assert_eq!(quoted("a \"b\" \\ c\nd"), "\"a \\\"b\\\" \\\\ cd\"");
    }

    fn git(cwd: &Path, args: &[&str], include: &Path) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "include.path")
            .env("GIT_CONFIG_VALUE_0", include)
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn a_commit_on_each_repository_names_its_identity() {
        let root = std::env::temp_dir().join(format!("git-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join(DIR);
        write(&dir, &identities()).unwrap();
        let include = dir.join(MAIN);
        let author = |name: &str, remote: &str| {
            let repo = root.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q"], &include);
            git(&repo, &["remote", "add", "origin", remote], &include);
            git(
                &repo,
                &["commit", "-q", "--allow-empty", "-m", "x"],
                &include,
            );
            git(&repo, &["log", "-1", "--format=%an <%ae> %cn"], &include)
        };
        assert_eq!(
            author("mine", "https://github.com/ada/mine.git"),
            "ada <1+ada@users.noreply.github.com> ada\n"
        );
        assert_eq!(
            author("mine-bare", "https://github.com/ADA/Mine"),
            "ada <1+ada@users.noreply.github.com> ada\n"
        );
        assert_eq!(
            author("other", "https://github.com/ada/mine-not.git"),
            "app[bot] <1+app[bot]@users.noreply.github.com> app[bot]\n"
        );

        // Rewritten without the repository: its commits are the default's again, and its file is gone.
        write(
            &dir,
            &GitIdentities {
                default: identity("app[bot]"),
                repos: Vec::new(),
            },
        )
        .unwrap();
        assert!(!dir.join("repo-0.gitconfig").exists());
        let repo = root.join("mine");
        git(
            &repo,
            &["commit", "-q", "--allow-empty", "-m", "y"],
            &include,
        );
        assert_eq!(
            git(&repo, &["log", "-1", "--format=%an"], &include),
            "app[bot]\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
