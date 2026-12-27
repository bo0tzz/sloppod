//! How sloppod names things on GitHub: session branches and pull requests. Shared so every crate that builds a
//! branch name or a pull request's link builds it the same way.

use sloppod_contracts::forge::RepoName;
use sloppod_contracts::{
    Grant, NAMED_BRANCHES, READ_WRITE, RepoGrant, SessionContext, capability, same_repo,
};
use uuid::Uuid;

/// What every session branch starts with.
pub const SESSION_PREFIX: &str = "sloppod/";

/// The branch a session pushes to; the same in every repository where it doesn't name its own branches.
pub fn session_branch(session: Uuid) -> String {
    format!("{SESSION_PREFIX}{}", &session.simple().to_string()[..8])
}

/// Whether `branch` is a session's own: its session branch, or one named after it (`<session branch>-<name>`).
/// Not `<session branch>/<name>`, which git can't have next to the session branch itself.
/// The name may only have letters, digits, `.`, `_` and `-`, so it means the same in a URL as in git: a `+` or `#` in
/// it would change which branch the GitHub API is asked about, e.g. when turning off auto-merge after a push.
pub fn is_session_branch(session_branch: &str, branch: &str) -> bool {
    branch == session_branch
        || branch
            .strip_prefix(session_branch)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
}

/// Whether `branch` is a name sloppod lets a session be granted: what [`is_session_branch`] allows in a name, and `/`
/// between non-empty parts (`renovate/rust-1.x`), so it means the same in a URL as in git. A part may not start with
/// `.` or end in `.` or `.lock`, which git refuses, and none is under `refs/`.
pub fn is_branch_name(branch: &str) -> bool {
    (1..=200).contains(&branch.len())
        // A name under `refs/` reads as a full ref wherever a branch is named, so it would mean two branches.
        && !branch.starts_with("refs/")
        && branch.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && !part.contains("..")
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// A repository grant's `branches` when the session pushes its session branch there: the default.
pub const SESSION_BRANCHES: &str = "session";

/// The params of a writable grant of `repo` to `session`: its session branch there, or with `branches` set to
/// [`NAMED_BRANCHES`], none, the session naming its own (ADR 2, 2026-12-10). Every place a session is granted a
/// repository it can push to builds them here.
pub fn writable_repo_params(
    repo: &str,
    session: Uuid,
    branches: Option<&str>,
) -> Result<serde_json::Value, String> {
    match branches {
        None | Some(SESSION_BRANCHES) => Ok(serde_json::json!({
            "repo": repo, "access": READ_WRITE, "branch": session_branch(session),
        })),
        Some(NAMED_BRANCHES) => Ok(serde_json::json!({
            "repo": repo, "access": READ_WRITE, "branches": NAMED_BRANCHES,
        })),
        Some(other) => Err(format!(
            "`branches` is \"{SESSION_BRANCHES}\" (the session pushes its session branch) or \"{NAMED_BRANCHES}\" \
             (it names its own, each granted by a person), not {other:?}"
        )),
    }
}

/// What a session may do to a branch it may push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MayPush {
    /// It may rewrite the branch's history (a push that isn't a fast-forward, or deleting it). A session's own branches
    /// it always may; a granted one only if the grant says so.
    pub force: bool,
}

/// Whether `session` may push `branch` of `repo`, and how: the one rule for which branches are a session's to push,
/// wherever that's decided (the git proxy, the branches proposals and plans name). Its session branch and branches
/// named after it on a repository it can push to, or a branch a `branch` grant names there (ADR 2, 2026-12-09). On a
/// repository where it names its own branches it has no session branch, so only granted ones, and never one under
/// `sloppod/`, which mustn't appear there (ADR 2, 2026-12-10).
pub fn may_push(session: &SessionContext, repo: &str, branch: &str) -> Option<MayPush> {
    let own = session.writable_repo_for(repo)?;
    match own.branch {
        Some(own) if is_session_branch(own, branch) => return Some(MayPush { force: true }),
        None if branch.starts_with(SESSION_PREFIX) => return None,
        _ => {}
    }
    granted_branch(session, repo, branch).map(|grant| MayPush {
        force: grant.params["force"].as_bool() == Some(true),
    })
}

/// Whether `branch` of `repo` is the session's own work, which only it pushes: its session branch or one named after
/// it, or, where it names its branches, one granted to it that the runtime found didn't exist when it asked
/// (`exists: false`). A granted branch that did, such as an open pull request's head, is pushed to by others too.
pub fn is_own_branch(session: &SessionContext, repo: &str, branch: &str) -> bool {
    match session.writable_repo_for(repo) {
        None => false,
        Some(RepoGrant {
            branch: Some(own), ..
        }) => is_session_branch(own, branch),
        Some(RepoGrant { branch: None, .. }) => granted_branch(session, repo, branch)
            .is_some_and(|g| g.params["pull"].is_null() && g.params["exists"] == false),
    }
}

/// Whether `branch` of `repo` is the session's session branch there or one named after it: a branch pushed to through
/// sloppod alone, so the push guard sees every push to it. Where the session names its branches it has none: a branch
/// granted to it there can be pushed to on GitHub by the user too, so a pull request from it is watched for pushes,
/// and set to merge with `propose_merge` rather than `auto_merge` (ADR 2, 2026-12-10).
pub fn is_guarded_branch(session: &SessionContext, repo: &str, branch: &str) -> bool {
    session
        .writable_repo_for(repo)
        .and_then(|g| g.branch)
        .is_some_and(|own| is_session_branch(own, branch))
}

/// The branches of `repo` that are the session's own work ([`is_own_branch`]) and that it can name without being
/// told: its session branch, or where it names its branches, the ones granted to it as new.
pub fn own_branches<'a>(session: &'a SessionContext, repo: &str) -> Vec<&'a str> {
    match session.writable_repo_for(repo) {
        None => Vec::new(),
        Some(RepoGrant {
            branch: Some(own), ..
        }) => vec![own],
        Some(RepoGrant { repo: held, .. }) => session
            .grants
            .iter()
            .filter(|g| {
                g.capability == capability::BRANCH
                    && g.param("repo").is_some_and(|r| same_repo(r, held))
            })
            .filter_map(|g| g.param("branch"))
            .filter(|b| is_own_branch(session, held, b))
            .collect(),
    }
}

/// The session's grant of `branch` on `repo`, if it holds one.
pub fn granted_branch<'a>(
    session: &'a SessionContext,
    repo: &str,
    branch: &str,
) -> Option<&'a Grant> {
    if !is_branch_name(branch) {
        return None;
    }
    session.grants.iter().find(|g| {
        g.capability == capability::BRANCH
            && g.param("repo").is_some_and(|r| same_repo(r, repo))
            && g.param("branch") == Some(branch)
    })
}

/// A pull request as a notice names it: the repository too, since a session can push to several.
pub fn pull_ref(repo: &str, number: u64) -> String {
    format!("{repo}#{number}")
}

/// Where the user finds a pull request, on the forge its repository is on (ADR 40).
pub fn pull_url(repo: &str, number: u64) -> String {
    match RepoName::parse(repo) {
        Some(repo) => repo.pull_url(number),
        None => format!("https://github.com/{repo}/pull/{number}"),
    }
}

/// Where the user finds an issue, on the forge its repository is on (ADR 40).
pub fn issue_url(repo: &str, number: u64) -> String {
    match RepoName::parse(repo) {
        Some(repo) => repo.issue_url(number),
        None => format!("https://github.com/{repo}/issues/{number}"),
    }
}

/// What ends a notice that a pull request needs merging by hand: the agent can't merge, so the next step is the user's.
pub const TELL_THE_USER: &str = "Tell the user, with the link, since you can't merge it yourself.";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sloppod_contracts::{Grant, SessionContext};

    fn session(grants: Vec<Grant>) -> SessionContext {
        SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants,
            role: Default::default(),
        }
    }

    #[test]
    fn branch_names_mean_the_same_in_a_url() {
        for good in ["main", "renovate/rust-1.x", "feat/a_b.c", "v1.2"] {
            assert!(is_branch_name(good), "{good}");
        }
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "a b",
            "a+b",
            "a#b",
            "a?b",
            "a%2fb",
            ".hidden",
            "a/.b",
            "a..b",
            "x.lock",
            "a/b.lock/c",
            "a~1",
            "a^",
            "a:b",
            "é",
            "refs/heads/x",
            "refs/tags/v1",
        ] {
            assert!(!is_branch_name(bad), "{bad}");
        }
        assert!(!is_branch_name(&"a".repeat(201)));
    }

    #[test]
    fn a_session_pushes_its_own_branches_and_the_ones_granted_it() {
        let repo = Grant::new(
            capability::REPO,
            json!({"repo": "o/r", "access": "rw", "branch": "sloppod/1234abcd"}),
        );
        let renovate = Grant::new(
            capability::BRANCH,
            json!({"repo": "o/r", "branch": "renovate/rust-1.x", "force": false, "pull": 640}),
        );
        let forced = Grant::new(
            capability::BRANCH,
            json!({"repo": "O/R", "branch": "feat/x", "force": true}),
        );
        let elsewhere = Grant::new(
            capability::BRANCH,
            json!({"repo": "o/other", "branch": "main", "force": true}),
        );
        let s = session(vec![
            repo.clone(),
            renovate.clone(),
            forced.clone(),
            elsewhere,
        ]);
        let own = Some(MayPush { force: true });
        assert_eq!(may_push(&s, "o/r", "sloppod/1234abcd"), own);
        assert_eq!(may_push(&s, "o/r", "sloppod/1234abcd-fix"), own);
        assert_eq!(
            may_push(&s, "o/r", "renovate/rust-1.x"),
            Some(MayPush { force: false })
        );
        assert_eq!(may_push(&s, "o/r", "feat/x"), Some(MayPush { force: true }));
        for refused in ["main", "renovate/rust-1.y", "sloppod/1234abcd/x", "feat/X"] {
            assert_eq!(may_push(&s, "o/r", refused), None, "{refused}");
        }
        // A branch grant reaches nothing on a repository the session can't push to.
        assert_eq!(may_push(&s, "o/other", "main"), None);
        let read_only = Grant::new(capability::REPO, json!({"repo": "o/r", "access": "ro"}));
        let s = session(vec![read_only, renovate, forced]);
        assert_eq!(may_push(&s, "o/r", "renovate/rust-1.x"), None);
        // A grant naming a branch that isn't safe in a URL counts for nothing.
        let odd = Grant::new(
            capability::BRANCH,
            json!({"repo": "o/r", "branch": "a#b", "force": true}),
        );
        assert_eq!(may_push(&session(vec![repo, odd]), "o/r", "a#b"), None);
    }

    #[test]
    fn where_the_session_names_its_branches_it_pushes_only_those_granted() {
        let id = Uuid::parse_str("1234abcd-0000-0000-0000-000000000000").unwrap();
        let named = Grant::new(
            capability::REPO,
            writable_repo_params("o/r", id, Some(NAMED_BRANCHES)).unwrap(),
        );
        let alongside = Grant::new(
            capability::REPO,
            writable_repo_params("o/mine", id, None).unwrap(),
        );
        let feat = Grant::new(
            capability::BRANCH,
            json!({"repo": "o/r", "branch": "feat/x", "force": false, "exists": false}),
        );
        // A grant of a `sloppod/*` branch made before the repository named its branches counts for nothing there.
        let stray = Grant::new(
            capability::BRANCH,
            json!({"repo": "o/r", "branch": "sloppod/1234abcd", "force": true}),
        );
        let s = session(vec![named.clone(), alongside, feat, stray]);
        assert!(s.names_branches("O/R"));
        assert!(!s.names_branches("o/mine"));
        // The mode is the writable grant's, not that of an older read-only one, either way round.
        let narrowed = |branches: Option<&str>| {
            let mut params = writable_repo_params("o/r", id, branches).unwrap();
            params["access"] = json!("ro");
            Grant::new(capability::REPO, params)
        };
        let s2 = session(vec![narrowed(None), named.clone()]);
        assert!(s2.names_branches("o/r"));
        let plain = Grant::new(
            capability::REPO,
            writable_repo_params("o/r", id, None).unwrap(),
        );
        assert!(!session(vec![narrowed(Some(NAMED_BRANCHES)), plain]).names_branches("o/r"));
        assert!(!session(vec![narrowed(Some(NAMED_BRANCHES))]).names_branches("o/r"));
        assert_eq!(
            may_push(&s, "o/r", "feat/x"),
            Some(MayPush { force: false })
        );
        for refused in [
            "sloppod/1234abcd",
            "sloppod/1234abcd-fix",
            "sloppod/other",
            "feat/y",
            "main",
        ] {
            assert_eq!(may_push(&s, "o/r", refused), None, "{refused}");
        }
        // The other repository keeps its session branch: the setting is per repository.
        assert_eq!(
            may_push(&s, "o/mine", "sloppod/1234abcd"),
            Some(MayPush { force: true })
        );
        assert_eq!(own_branches(&s, "o/r"), vec!["feat/x"]);
        assert_eq!(own_branches(&s, "o/mine"), vec!["sloppod/1234abcd"]);
        assert!(is_own_branch(&s, "o/r", "feat/x"));
        // Without the session branch, nothing is pushed there before a branch is granted.
        let bare = session(vec![named]);
        assert_eq!(may_push(&bare, "o/r", "sloppod/1234abcd"), None);
        assert!(own_branches(&bare, "o/r").is_empty());
        assert!(writable_repo_params("o/r", id, Some("other")).is_err());
    }
}

/// A hidden mark for the `item`th thing a proposal puts on GitHub (an issue, a comment). Carrying the proposal out
/// again (a restart before its outcome was recorded) looks for this, rather than for something that only says the
/// same, which could be anyone's (#346).
pub fn proposal_marker(proposal: Uuid, item: usize) -> String {
    format!("<!-- sloppod:proposal/{proposal}/{item} -->")
}

/// The proposal and item of each [`proposal_marker`] in `text`.
pub fn proposal_marks(text: &str) -> Vec<(Uuid, usize)> {
    text.split("<!-- sloppod:proposal/")
        .skip(1)
        .filter_map(|rest| {
            let (mark, _) = rest.split_once(" -->")?;
            let (proposal, item) = mark.split_once('/')?;
            Some((proposal.parse().ok()?, item.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod marker_tests {
    use super::*;

    #[test]
    fn proposal_marks_read_back() {
        let proposal = Uuid::now_v7();
        let text = format!("Body\n\n{}", proposal_marker(proposal, 3));
        assert_eq!(proposal_marks(&text), [(proposal, 3)]);
        assert!(proposal_marks("<!-- sloppod:proposal/nope/1 -->").is_empty());
        assert!(proposal_marks("plain").is_empty());
    }
}
