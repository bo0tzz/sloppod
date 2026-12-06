//! How sloppod names things on GitHub: session branches and pull requests. Shared so every crate that builds a
//! branch name or a pull request's link builds it the same way.

use uuid::Uuid;

/// The branch a session pushes to; the same in every repository it can write to.
pub fn session_branch(session: Uuid) -> String {
    format!("sloppod/{}", &session.simple().to_string()[..8])
}

/// Whether a session may push `branch`: its session branch, or one named after it (`<session branch>-<name>`).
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

/// A pull request as a notice names it: the repository too, since a session can push to several.
pub fn pull_ref(repo: &str, number: u64) -> String {
    format!("{repo}#{number}")
}

/// Where the user finds a pull request.
pub fn pull_url(repo: &str, number: u64) -> String {
    format!("https://github.com/{repo}/pull/{number}")
}

/// What ends a notice that a pull request needs merging by hand: the agent can't merge, so the next step is the user's.
pub const TELL_THE_USER: &str = "Tell the user, with the link, since you can't merge it yourself.";
