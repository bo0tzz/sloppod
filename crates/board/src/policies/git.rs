//! What sessions' git requests may do, whichever forge they go to (ADR 11, ADR 40): reading them, and the rules for
//! pushes and re-runs. Every forge's policy decides by these, so a rule holds on all of them or on none.

use sloppod_contracts::forge::Forge;
use sloppod_contracts::github::repo_path;
use sloppod_contracts::{
    Decision, Error, HttpRequest, RepoGrant, Result, SessionContext, operation, same_repo,
};
use sloppod_github::names::{granted_branch, is_own_branch, may_push};

use super::pack;

/// The grant a push to `repo` goes by, or the refusal of a session that may not push there.
pub(super) fn push_grant<'a>(
    session: &'a SessionContext,
    repo: &str,
) -> std::result::Result<RepoGrant<'a>, Decision> {
    let Some(grant) = session.writable_repo_for(repo) else {
        let writable: Vec<&str> = session.writable_repos().map(|g| g.repo).collect();
        let can = if writable.is_empty() {
            String::new()
        } else {
            format!(" (it can push to {})", writable.join(", "))
        };
        let next = session.role.repo_next_step();
        return Err(Decision::deny(format!(
            "sloppod: this session can't push to {repo}{can}{next}.\n"
        )));
    };
    if !session.repo_covers(grant.repo, operation::PUSH) {
        return Err(Decision::deny(format!(
            "sloppod: this session's grant of {} doesn't cover pushing to it.\n",
            grant.repo
        )));
    }
    Ok(grant)
}

/// The refs a `git-receive-pack` request updates; none for git's probe ([`is_push_probe`]), and a refusal when they
/// can't be read.
pub(super) fn read_push(request: &HttpRequest) -> std::result::Result<Option<Push>, Decision> {
    match pushed_refs(&request.body) {
        Some(push) if !push.refs.is_empty() => Ok(Some(push)),
        // Before a push larger than its post buffer, git checks it can talk to the server with a request that updates
        // nothing.
        _ if is_push_probe(request) => Ok(None),
        _ => Err(Decision::deny(
            "sloppod: could not read which refs this push updates.\n",
        )),
    }
}

/// How long asking the forge whether a push to a granted branch is a fast-forward may take, leaving the rest of Envoy's
/// 10 s for the push's token and its auto-merge checks.
const ASK_ANCESTRY_FOR: std::time::Duration = std::time::Duration::from_secs(4);

/// Why a push to `repo`, whose session branch is `branch` (none where the session names its branches), is refused, if it
/// is: it updates a branch the session may not push ([`may_push`]), or rewrites the history of a granted branch whose
/// grant doesn't allow that (ADR 11, 2026-12-09): deleting it, or moving it to a commit that doesn't have its head in
/// its history.
pub(super) async fn refuse_push(
    session: &SessionContext,
    forge: &dyn Forge,
    repo: &str,
    branch: Option<&str>,
    request: &HttpRequest,
    push: &Push,
) -> Result<Option<String>> {
    let mut pushed: Option<pack::Commits> = None;
    // Envoy waits 10 seconds for the whole decision (ADR 11), which also reads tokens and auto-merge: questions to
    // the forge about ancestry get at most this long, and at most `pack::ASKED` of them, across the push's refs; what's
    // unanswered is unknown.
    let deadline = tokio::time::Instant::now() + ASK_ANCESTRY_FOR;
    let mut asked = 0;
    for ((name, old), new) in push.refs.iter().zip(&push.old).zip(&push.new) {
        let Some((granted, right)) = name
            .strip_prefix("refs/heads/")
            .and_then(|b| Some((b, may_push(session, repo, b)?)))
        else {
            return Ok(Some(match branch {
                Some(branch) => format!(
                    "sloppod: pushes may only update your session branch `{branch}`, branches named after it \
                     (`{branch}-<name>`) or a branch granted to this session, so `{name}` was refused. Push with \
                     `git push origin HEAD:{branch}`. To get changes into another branch, propose a pull request \
                     with the propose_pull_request tool; to push to one, such as an open pull request's head, ask \
                     for it with request_grant (`branch`)."
                ),
                None => format!(
                    "sloppod: on {repo} you name your own branches, and may push only those granted to this \
                     session, never one under `sloppod/`, so `{name}` was refused. Ask for the branch you want \
                     with request_grant (`branch`, with {{\"repo\": \"{repo}\", \"branch\": \"<name>\"}}); once a \
                     person grants it, push to it."
                ),
            }));
        };
        if right.force || is_deletion(old) {
            continue;
        }
        let again = "If rewriting its history is what's needed, ask for the branch again with request_grant and \
                     `force: true`.";
        if is_deletion(new) {
            return Ok(Some(format!(
                "sloppod: `{granted}` is granted to this session without force-push, and deleting it would end \
                 its history. {again}"
            )));
        }
        let pushed = pushed.get_or_insert_with(|| {
            pack::commits(request.body.get(push.rest..).unwrap_or_default())
        });
        let descends =
            |commit: String| async move { Ok(forge.descends_from(repo, old, &commit).await?) };
        match pack::fast_forward(pushed, old, new, descends, deadline, &mut asked)
            .await
            .map_err(|e| Error::new(e.to_string()))?
        {
            Some(true) => {}
            Some(false) => {
                return Ok(Some(format!(
                    "sloppod: `{granted}` is granted to this session without force-push, and this push isn't a \
                     fast-forward: it would rewrite the branch's history. Fetch it, rebase your commits onto (or \
                     merge) `origin/{granted}`, and push again. {again}"
                )));
            }
            None => {
                return Ok(Some(format!(
                    "sloppod: `{granted}` is granted to this session without force-push, and sloppod couldn't \
                     tell that this push only adds to its history. Fetch it, make sure your commits build on \
                     `origin/{granted}`, and push again with `git push --no-thin`, or fewer commits at a time. \
                     {again}"
                )));
            }
        }
    }
    Ok(None)
}

/// What a push is told that turned auto-merge off on `pulls`, whose head `branch` is, and doesn't go through for it.
pub(super) fn merge_called_off(repo: &str, branch: &str, pulls: &[u64]) -> String {
    let pulls: Vec<String> = pulls
        .iter()
        .map(|n| crate::pulls::pull_ref(repo, *n))
        .collect();
    format!(
        "sloppod: `{branch}` is the head of {}, which was set to merge once its checks pass. New commits there haven't \
         been reviewed, so auto-merge is now off and it needs merging by hand. Push again to go ahead. {}",
        pulls.join(", "),
        crate::pulls::TELL_THE_USER
    )
}

/// Hands the board the branches a push that's let through sets, each with its commit: it reads each once the push has
/// landed (ADR 33).
pub(super) fn landing_on_board(
    board: &crate::board::Pushes,
    session: &SessionContext,
    repo: &str,
    landing: Vec<(String, String)>,
) {
    let Ok(session_id) = session.session_id.parse() else {
        return;
    };
    for (branch, sha) in landing {
        board.send(crate::board::Pushed {
            owner: session.owner.clone(),
            credential: session.repo_credential(repo).map(str::to_owned),
            session: session_id,
            repo: repo.to_owned(),
            granted: (!is_own_branch(session, repo, &branch))
                .then(|| granted_branch(session, repo, &branch))
                .flatten()
                .map(|g| crate::board::Granted {
                    pull: g.params["pull"].as_u64(),
                }),
            branch,
            sha,
        });
    }
}

/// Whether the session may re-run CI on `repo` at all: what already ran there runs again, so it takes no more than being
/// allowed to push.
pub(super) fn may_rerun(session: &SessionContext, repo: &str) -> bool {
    session.writable_repo_for(repo).is_some() && session.repo_covers(repo, operation::PUSH)
}

/// Why a CI run on `branch` of `head_repo` isn't one the session may re-run on `repo`, if it isn't: only runs of
/// branches it may push are ([`may_push`]), and one from a fork's branch of the same name isn't the session's.
pub(super) fn not_its_run(
    session: &SessionContext,
    repo: &str,
    head_repo: &str,
    branch: &str,
) -> Option<String> {
    (!same_repo(head_repo, repo) || may_push(session, repo, branch).is_none()).then(|| {
        format!("the run is of `{branch}` in {head_repo}, not a branch this session may push")
    })
}

/// What a refused write to `forge` (its name, for the agent) is told: what to propose instead.
pub(super) fn proposal_hint(forge: &str, what: &str, session: &SessionContext) -> String {
    // A review session has none of the proposal tools, so there's nothing to point it to.
    if !session.role.acts() {
        return format!(
            "sloppod: {what}. This session can't make {forge} writes or propose them.\n"
        );
    }
    let pull_request = match session.writable_repo() {
        Some(grant) => match grant.branch {
            Some(branch) => format!(
                "to open a pull request, push to your session branch `{branch}` and call the propose_pull_request tool"
            ),
            None => "to open a pull request, push to a branch granted to you (request_grant, `branch`) and call the \
                     propose_pull_request tool"
                .to_owned(),
        },
        None => format!(
            "to change a repository, {}, then push to your session branch and call propose_pull_request",
            session.role.repo_advice().unwrap_or_default()
        ),
    };
    format!(
        "sloppod: {what}. Outward actions go through human review: {pull_request}. Issues are filed with \
         propose_issues; propose_issue_updates and propose_pull_request_updates comment on, edit and close existing \
         issues and open pull requests; propose_stack opens pull requests that build on each other, and \
         request_code_review has a branch reviewed without proposing anything. Other {forge} writes (reviews, \
         releases) aren't available to sessions yet.\n"
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Service {
    UploadPack,
    ReceivePack,
}

#[derive(Debug)]
pub(super) struct GitRequest {
    /// `owner/name`, as the path has it.
    pub repo: String,
    pub service: Service,
    /// `GET info/refs`, as opposed to the `POST` carrying the actual exchange.
    pub advertisement: bool,
}

impl GitRequest {
    pub fn parse(request: &HttpRequest) -> Option<Self> {
        let (repo, rest) = repo_path(request.path_only(), "/")?;
        let (service, advertisement) = match (request.method.as_str(), rest) {
            ("GET", "info/refs") => {
                let query = request.query().unwrap_or_default();
                let service = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("service="))?;
                match service {
                    "git-upload-pack" => (Service::UploadPack, true),
                    "git-receive-pack" => (Service::ReceivePack, true),
                    _ => return None,
                }
            }
            ("POST", "git-upload-pack") => (Service::UploadPack, false),
            ("POST", "git-receive-pack") => (Service::ReceivePack, false),
            _ => return None,
        };
        Some(Self {
            repo,
            service,
            advertisement,
        })
    }
}

/// A `git-receive-pack` request's ref updates and the capabilities the client asked for.
pub(super) struct Push {
    pub refs: Vec<String>,
    /// The commit each of `refs` was at, as the client saw it.
    pub old: Vec<String>,
    /// The commit each of `refs` is set to.
    pub new: Vec<String>,
    pub capabilities: Vec<String>,
    /// Where what follows the commands (push options, the pack) starts in the body.
    rest: usize,
}

/// The all-zero commit git sets a ref to when deleting it.
pub(super) fn is_deletion(sha: &str) -> bool {
    sha.bytes().all(|b| b == b'0')
}

fn pkt(line: &str) -> String {
    format!("{:04x}{line}", line.len() + 4)
}

impl Push {
    /// Whether the client sends push options with it: whether it asks for them, since a server that isn't asked reads
    /// none.
    pub fn has_options(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| c == "push-options" || c.starts_with("push-options="))
    }

    /// Refuses the whole push in git's own response format, so git shows the reason as `remote:` output and
    /// `! [remote rejected]` lines instead of a bare HTTP error.
    pub fn reject(&self, message: &str) -> Decision {
        let mut report = pkt("unpack ok\n");
        for name in &self.refs {
            report.push_str(&pkt(&format!("ng {name} refused by sloppod, see above\n")));
        }
        report.push_str("0000");
        let sideband = self
            .capabilities
            .iter()
            .any(|c| c == "side-band-64k" || c == "side-band");
        let body = if sideband {
            let mut body = pkt(&format!("\u{2}{message}\n"));
            // Band 1 carries the report; it would need splitting past 64k, which a ref list never reaches.
            body.push_str(&pkt(&format!("\u{1}{report}")));
            body.push_str("0000");
            body
        } else {
            report
        };
        Decision::Deny {
            status: 200,
            message: body,
            content_type: Some("application/x-git-receive-pack-result".into()),
            expected: false,
        }
    }
}

/// git's probe before a large push: a `git-receive-pack` request with no commands, just a flush packet.
pub(super) fn is_push_probe(request: &HttpRequest) -> bool {
    !request.body_truncated && request.body == b"0000"
}

/// Reads the leading pkt-lines of a `git-receive-pack` request.
pub(super) fn pushed_refs(body: &[u8]) -> Option<Push> {
    let mut push = Push {
        refs: Vec::new(),
        old: Vec::new(),
        new: Vec::new(),
        capabilities: Vec::new(),
        rest: 0,
    };
    let mut rest = body;
    loop {
        if rest.len() < 4 {
            return None;
        }
        let len = usize::from_str_radix(std::str::from_utf8(&rest[..4]).ok()?, 16).ok()?;
        if len == 0 {
            push.rest = body.len() - rest.len() + 4;
            return Some(push);
        }
        if len < 4 || rest.len() < len {
            return None;
        }
        let line = &rest[4..len];
        rest = &rest[len..];
        let mut parts = line.splitn(2, |b| *b == 0);
        let command = std::str::from_utf8(parts.next()?)
            .ok()?
            .trim_end_matches('\n');
        if let Some(capabilities) = parts.next() {
            // git takes the capabilities of every line that has some, each list up to its next NUL: read any less and a
            // client could ask for one unseen.
            push.capabilities.extend(
                std::str::from_utf8(capabilities)
                    .ok()?
                    .split(|c: char| c.is_whitespace() || c == '\0')
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned),
            );
        }
        if command.starts_with("shallow ") {
            continue;
        }
        // A signed push starts with a push certificate; not supported.
        if command.starts_with("push-cert") {
            return None;
        }
        let mut fields = command.split(' ');
        let (old, new, name) = (fields.next()?, fields.next()?, fields.next()?);
        push.refs.push(name.to_owned());
        push.old.push(old.to_owned());
        push.new.push(new.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_s_capabilities_are_those_of_every_line_that_has_some() {
        let zero = "0".repeat(40);
        let new = "a".repeat(40);
        let push = |lines: &[&str]| {
            let mut body = String::new();
            for (n, capabilities) in lines.iter().enumerate() {
                body.push_str(&pkt(&format!(
                    "{zero} {new} refs/heads/b{n}{capabilities}\n"
                )));
            }
            body.push_str("0000");
            pushed_refs(body.as_bytes()).unwrap()
        };
        let both = push(&["\0report-status push-options", "\0side-band-64k"]);
        assert_eq!(
            both.capabilities,
            ["report-status", "push-options", "side-band-64k"]
        );
        assert!(both.has_options());
        assert!(push(&["\0push-options\0x"]).has_options());
        assert!(push(&["\0push-options=x"]).has_options());
        assert!(!push(&["\0report-status agent=push-options", ""]).has_options());
        assert!(!push(&[""]).has_options());
    }
}
