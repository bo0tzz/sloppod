//! A Forgejo as the sessions with a repository there reach it (ADR 40). A token of the user's reaches more than any one
//! session is granted, and nothing on the Forgejo narrows it, so what's decided here is the only thing between a
//! session and the rest of what the token reaches: it goes on a request only when the request is about one repository
//! the session is granted, and only on the routes listed in [`READABLE`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sloppod_accounts::credentials::Credentials;
use sloppod_contracts::forge::{Forge, RepoName, RunHead, RunRef};
use sloppod_contracts::github::clone_instead;
use sloppod_contracts::{
    Decision, HttpRequest, Manifest, RequestPolicy, Result, SessionContext, capability,
    repo_from_git_path,
};
use sloppod_forgejo::Forgejo;
use sloppod_github::{PushLog, acting_span};
use tracing::Instrument;

use super::git::{self, GitRequest, Push, Service, proposal_hint};

/// Cloning, reading and guarded pushes on the Forgejos the session's `repo` grants name, each with the token its grant
/// names. Everything else that writes goes through proposals.
pub struct ForgejoPolicy {
    tokens: Arc<dyn Tokens>,
    pushes: Arc<dyn PushLog>,
    board: Arc<crate::board::Pushes>,
}

/// Where the policy gets the client a grant's token acts with.
#[async_trait]
trait Tokens: Send + Sync {
    async fn acting(
        &self,
        owner: &str,
        repo: &str,
        credential: &str,
    ) -> anyhow::Result<Arc<dyn Acting>>;
}

/// What the policy needs of a Forgejo's client.
#[async_trait]
trait Acting: Send + Sync {
    fn host(&self) -> &str;
    fn login(&self) -> &str;
    fn git_authorization(&self) -> String;
    fn api_authorization(&self) -> String;
    fn forge(&self) -> &dyn Forge;
    async fn cancel_auto_merge(&self, repo: &str, branch: &str) -> Result<Vec<u64>>;
    async fn run_head(&self, repo: &str, run: RunRef) -> Result<Option<RunHead>>;
}

#[async_trait]
impl Tokens for Credentials {
    async fn acting(
        &self,
        owner: &str,
        repo: &str,
        credential: &str,
    ) -> anyhow::Result<Arc<dyn Acting>> {
        Ok(self.forgejo_for(owner, repo, Some(credential)).await?)
    }
}

#[async_trait]
impl Acting for Forgejo {
    fn host(&self) -> &str {
        Forgejo::host(self)
    }

    fn login(&self) -> &str {
        Forgejo::login(self)
    }

    fn git_authorization(&self) -> String {
        Forgejo::git_authorization(self)
    }

    fn api_authorization(&self) -> String {
        Forgejo::api_authorization(self)
    }

    fn forge(&self) -> &dyn Forge {
        self
    }

    async fn cancel_auto_merge(&self, repo: &str, branch: &str) -> Result<Vec<u64>> {
        Forgejo::cancel_auto_merge(self, repo, branch).await
    }

    async fn run_head(&self, repo: &str, run: RunRef) -> Result<Option<RunHead>> {
        Forgejo::run_head(self, repo, run).await
    }
}

/// How long looking a CI run up may take, and cancelling merges before a push, inside Envoy's 10 s for the whole
/// decision.
const LOOKUP_FOR: Duration = Duration::from_secs(6);
const CANCEL_FOR: Duration = Duration::from_secs(4);

/// The headers no request keeps: by `Sudo`, a site administrator's token acts as whoever it names.
const REMOVED: &str = "sudo";

/// Query keys no request may have: `sudo` is the header's twin, and the others bring a token, which only the runtime
/// does.
const REFUSED_KEYS: &[&str] = &["sudo", "token", "access_token"];

/// The routes of a granted repository that are read with the token, as what follows `/api/v1/repos/<owner>/<name>/`:
/// `#` is a number, `*` one segment and `**` all that's left. Any other is refused: some hand out secrets (a runner's
/// registration token is a `GET`), some show settings, and some answer with what other repositories hold, which the
/// token can read and the session isn't granted (`forks`, and an issue's `timeline`, `dependencies` and `blocks`).
const READABLE: &[&str] = &[
    "",
    "actions/artifacts",
    "actions/artifacts/#",
    "actions/artifacts/#/zip",
    "actions/jobs/#",
    "actions/jobs/#/logs",
    "actions/runs",
    "actions/runs/#",
    "actions/runs/#/artifacts",
    "actions/runs/#/jobs",
    "actions/runs/#/logs",
    "actions/tasks",
    "actions/workflows",
    "actions/workflows/*",
    "archive/**",
    "branches",
    "branches/**",
    "commits",
    "commits/*/pull",
    "commits/*/status",
    "commits/*/statuses",
    "compare/**",
    "git/commits/*",
    "git/notes/*",
    "git/refs",
    "git/refs/**",
    "git/tags/*",
    "git/trees/*",
    "issues",
    "issues/comments",
    "issues/comments/#",
    "issues/comments/#/assets",
    "issues/comments/#/assets/#",
    "issues/comments/#/reactions",
    "issues/pinned",
    "issues/#",
    "issues/#/assets",
    "issues/#/assets/#",
    "issues/#/comments",
    "issues/#/labels",
    "issues/#/reactions",
    "labels",
    "labels/#",
    "languages",
    "milestones",
    // By its number or its title.
    "milestones/*",
    "pulls",
    "pulls/pinned",
    "pulls/#",
    "pulls/#.diff",
    "pulls/#.patch",
    "pulls/#/commits",
    "pulls/#/files",
    "pulls/#/merge",
    "pulls/#/reviews",
    "pulls/#/reviews/#",
    "pulls/#/reviews/#/comments",
    "pulls/#/reviews/#/comments/#",
    "releases",
    "releases/latest",
    "releases/tags/*",
    "releases/#",
    "releases/#/assets",
    "releases/#/assets/#",
    "statuses/*",
    "tags",
    "tags/**",
    "topics",
];

/// A path about one repository in the API.
struct ApiRepo<'a> {
    /// Its whole name.
    repo: String,
    /// What follows the repository, as it was sent and as it decodes.
    sent: Vec<&'a str>,
    read: Vec<String>,
}

impl<'a> ApiRepo<'a> {
    /// `segments` are `path`'s, decoded. None when the path names no repository, which one written as no Forgejo does
    /// (`r.git`, a `/` encoded into a name) counts as: it goes without a token.
    fn parse(host: &str, path: &'a str, segments: &[String]) -> Option<Self> {
        if !path.starts_with("/api/v1/repos/") {
            return None;
        }
        let [_, _, _, owner, name, read @ ..] = segments else {
            return None;
        };
        let repo = format!("{host}/{owner}/{name}");
        RepoName::parse(&repo)?.host?;
        Some(Self {
            repo,
            sent: path.split('/').filter(|s| !s.is_empty()).skip(5).collect(),
            read: read.to_vec(),
        })
    }

    /// Whether it's a route that hands over a file rather than the repository.
    fn is_one_file(&self) -> bool {
        match self.read.first().map(String::as_str) {
            Some("contents" | "raw" | "media") => true,
            Some("git") => self.read.get(1).is_some_and(|what| what == "blobs"),
            _ => false,
        }
    }

    /// Whether it's one of [`READABLE`], written so that nothing between here and the Forgejo can read it as another.
    fn is_readable(&self) -> bool {
        // `<user>:<branch>` compares with a fork, which the Forgejo doesn't check that the token may read.
        let elsewhere = self.read.first().is_some_and(|what| what == "compare")
            && self.read.iter().any(|segment| segment.contains(':'));
        !elsewhere && READABLE.iter().any(|route| self.is(route))
    }

    fn is(&self, route: &str) -> bool {
        let mut at = 0;
        for part in route.split('/').filter(|p| !p.is_empty()) {
            if part == "**" {
                return at < self.read.len()
                    && self.read[at..].iter().all(|segment| {
                        // A branch's `/` may be encoded; read either way, it's in the same route.
                        segment
                            .split('/')
                            .all(|s| !matches!(s, "" | "." | "..") && reads_one_way(s))
                    });
            }
            let (Some(sent), Some(read)) = (self.sent.get(at), self.read.get(at)) else {
                return false;
            };
            let same = match part.split_once('#') {
                Some((before, after)) => sent
                    .strip_prefix(before)
                    .and_then(|s| s.strip_suffix(after))
                    .is_some_and(is_number),
                None if part == "*" => reads_one_way(read),
                None => *sent == part,
            };
            if !same {
                return false;
            }
            at += 1;
        }
        at == self.read.len()
    }

    /// The CI run or job a re-run is of: `actions/runs/<id>/rerun`, `actions/jobs/<id>/rerun`.
    fn rerun(&self) -> Option<RunRef> {
        match self.sent.as_slice() {
            ["actions", "runs", id, "rerun"] if is_number(id) => {
                Some(RunRef::Run(id.parse().ok()?))
            }
            ["actions", "jobs", id, "rerun"] if is_number(id) => {
                Some(RunRef::Job(id.parse().ok()?))
            }
            _ => None,
        }
    }
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a decoded segment is the same to whoever decodes it again or splits it on what it decoded to.
fn reads_one_way(segment: &str) -> bool {
    !segment
        .chars()
        .any(|c| matches!(c, '/' | '\\' | '%' | '?' | '#') || c.is_control())
}

/// The repository whose file a web page shows (`/<owner>/<name>/src|raw|media/…`), by its whole name.
fn web_file(host: &str, segments: &[String]) -> Option<String> {
    let [owner, name, view, _, ..] = segments else {
        return None;
    };
    let repo = format!("{host}/{owner}/{}", repo_from_git_path(name));
    (matches!(view.as_str(), "src" | "raw" | "media") && RepoName::parse(&repo)?.host.is_some())
        .then_some(repo)
}

/// The key in the query that no request may have, if it has one, decoded and in whatever case.
fn refused_key(request: &HttpRequest) -> Option<&'static str> {
    request
        .query()
        .unwrap_or_default()
        .split(['&', ';'])
        .find_map(|pair| {
            let key = pair.split('=').next().unwrap_or_default().replace('+', " ");
            let key = percent_encoding::percent_decode_str(&key).decode_utf8_lossy();
            REFUSED_KEYS
                .iter()
                .find(|refused| key.trim().eq_ignore_ascii_case(refused))
                .copied()
        })
}

/// Whether a request carries a body, or says it does.
fn has_body(request: &HttpRequest) -> bool {
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    !request.body.is_empty()
        || request.body_truncated
        || header("content-length").is_some_and(|length| length.trim() != "0")
        || header("transfer-encoding").is_some()
}

/// A request sent on as it is, with no credential.
fn anonymous() -> Decision {
    Decision::allow_with(Vec::new(), vec![REMOVED.into()])
}

fn with_token(authorization: String) -> Decision {
    Decision::allow_with(
        vec![("authorization".into(), authorization)],
        vec![REMOVED.into()],
    )
}

/// Every request made with a token of the user's is logged with the session and the grant's credential (ADR 28).
fn audit(session: &SessionContext, client: &dyn Acting, repo: &str, request: &HttpRequest) {
    tracing::info!(
        session = %session.session_id,
        credential = session.repo_credential(repo).unwrap_or_default(),
        as_user = client.login(),
        %repo,
        method = %request.method,
        path = %request.path_only(),
        "request with the owner's Forgejo token"
    );
}

impl ForgejoPolicy {
    pub fn new(
        credentials: Arc<Credentials>,
        pushes: Arc<dyn PushLog>,
        board: Arc<crate::board::Pushes>,
    ) -> Self {
        Self {
            tokens: credentials,
            pushes,
            board,
        }
    }

    /// The client acting with the token the session's grant of `repo` names. None without such a grant or a token in
    /// it; a token that can't be used, or is for another host than the request's, is a refusal, never a request without
    /// one.
    async fn acting_as(
        &self,
        session: &SessionContext,
        request: &HttpRequest,
        repo: &str,
    ) -> std::result::Result<Option<Arc<dyn Acting>>, Decision> {
        let Some(credential) = session.repo_credential(repo) else {
            return Ok(None);
        };
        let refuse = |why: String| {
            Decision::deny(format!(
                "sloppod: this session acts on {repo} with a Forgejo token of the user's that can't be used ({why}). \
                 Tell the user; they can switch the grant to another token in the session's grants.\n"
            ))
        };
        match self.tokens.acting(&session.owner, repo, credential).await {
            Ok(client) if client.host().eq_ignore_ascii_case(&request.host) => Ok(Some(client)),
            Ok(client) => Err(refuse(format!(
                "it's for {}, not {}",
                client.host(),
                request.host
            ))),
            Err(e) => Err(refuse(e.to_string())),
        }
    }

    async fn git(
        &self,
        session: &SessionContext,
        request: &HttpRequest,
        git: GitRequest,
    ) -> Result<Decision> {
        // A wiki (`r.wiki`) is a repository of its own to git, and no grant's: a grant's name can't end so.
        let named = format!("{}/{}", request.host, git.repo);
        match git.service {
            Service::UploadPack => Ok(match self.acting_as(session, request, &named).await {
                Ok(Some(client)) => {
                    audit(session, client.as_ref(), &named, request);
                    with_token(client.git_authorization())
                }
                Ok(None) => anonymous(),
                Err(refusal) => refusal,
            }),
            Service::ReceivePack => {
                let grant = match git::push_grant(session, &named) {
                    Ok(grant) => grant,
                    Err(refusal) => return Ok(refusal),
                };
                let repo = grant.repo;
                let client = match self.acting_as(session, request, repo).await {
                    Ok(Some(client)) => client,
                    Ok(None) => {
                        return Ok(Decision::deny(format!(
                            "sloppod: this session's grant of {repo} names no token to push with. Tell the user.\n"
                        )));
                    }
                    Err(refusal) => return Ok(refusal),
                };
                // Before the guard, which may refuse the push, so every push made as the user is logged.
                audit(session, client.as_ref(), repo, request);
                if !git.advertisement {
                    let push = match git::read_push(request) {
                        Ok(push) => push,
                        Err(refusal) => return Ok(refusal),
                    };
                    if let Some(push) = push {
                        if push.has_options() {
                            return Ok(push.reject(
                                "sloppod: push options (`git push -o`, or push.pushOption in git's config) aren't \
                                 let through: on a Forgejo they can change the repository's settings, such as who \
                                 can see it. Push again without them.",
                            ));
                        }
                        let refusal = git::refuse_push(
                            session,
                            client.forge(),
                            repo,
                            grant.branch,
                            request,
                            &push,
                        )
                        .await
                        .unwrap_or_else(|e| {
                            Some(format!(
                                "sloppod: couldn't check what this push does to its branches ({e}), so it was \
                                 refused. Try again in a while."
                            ))
                        });
                        if let Some(refusal) = refusal {
                            return Ok(push.reject(&refusal));
                        }
                        let landing = landing(&push);
                        if let Some(refusal) =
                            self.call_off_merges(client.as_ref(), repo, &landing).await
                        {
                            return Ok(push.reject(&refusal));
                        }
                        let set = landing
                            .into_iter()
                            .map(|(branch, _, new)| (branch, new))
                            .collect();
                        git::landing_on_board(&self.board, session, repo, set);
                    }
                }
                Ok(with_token(client.git_authorization()))
            }
        }
    }

    /// Cancels the scheduled merges of the pull requests a push changes, and says why the push doesn't go through, if it
    /// doesn't: what was reviewed is all that may merge (ADR 3), and a Forgejo merges whatever the head is by then.
    ///
    /// The push is logged first, so whoever schedules a merge can tell: a merge scheduled before the cancelling is
    /// cancelled, and one scheduled after it finds the push in the log. Nothing turns a merge back on once the push has
    /// landed, as [`crate::rebases`] does on GitHub, since a Forgejo can't be held to the commit that was rechecked.
    async fn call_off_merges(
        &self,
        client: &dyn Acting,
        repo: &str,
        landing: &[(String, String, String)],
    ) -> Option<String> {
        for (branch, old, _) in landing {
            if let Err(e) = self.pushes.admit(repo, branch, old).await {
                return Some(unsure_of_merges(branch, &e.to_string()));
            }
        }
        let mut said = Vec::new();
        let cancelling = async {
            for (branch, _, _) in landing {
                match client.cancel_auto_merge(repo, branch).await {
                    Ok(pulls) if pulls.is_empty() => {}
                    Ok(pulls) => said.push(git::merge_called_off(repo, branch, &pulls)),
                    Err(e) => {
                        said.push(unsure_of_merges(branch, &e.to_string()));
                        return;
                    }
                }
            }
        };
        if tokio::time::timeout(CANCEL_FOR, cancelling).await.is_err() {
            said.push(unsure_of_merges(repo, "asking took too long"));
        }
        (!said.is_empty()).then(|| said.join("\n"))
    }

    async fn api(
        &self,
        session: &SessionContext,
        request: &HttpRequest,
        segments: &[String],
    ) -> Result<Decision> {
        let read = matches!(request.method.as_str(), "GET" | "HEAD");
        let path = request.path_only();
        let named = ApiRepo::parse(&request.host, path, segments);
        if let Some(api) = &named {
            if read && api.is_one_file() {
                return Ok(clone_refusal(&api.repo));
            }
            if request.method == "POST"
                && let Some(run) = api.rerun()
            {
                let span = acting_span(&session.session_id, session.repo_credential(&api.repo));
                return self
                    .rerun(session, request, &api.repo, run)
                    .instrument(span)
                    .await;
            }
            if read && session.repo_credential(&api.repo).is_some() {
                if !api.is_readable() {
                    return Ok(Decision::deny(format!(
                        "sloppod: sessions don't read {path} on {}: of a repository granted to them they read its \
                         branches, commits, comparisons of its own branches, tags, issues, pull requests, labels, \
                         milestones, releases, archives and CI runs through the API, not its settings, secrets, \
                         webhooks, people or what links it to other repositories. What's in the repository, read in \
                         a clone.\n",
                        request.host
                    )));
                }
                return Ok(match self.acting_as(session, request, &api.repo).await {
                    Ok(Some(client)) => {
                        audit(session, client.as_ref(), &api.repo, request);
                        with_token(client.api_authorization())
                    }
                    Ok(None) => anonymous(),
                    Err(refusal) => refusal,
                });
            }
        }
        if read {
            return Ok(anonymous());
        }
        Ok(refused_write(session, request))
    }

    /// Re-running a CI run, or one of its jobs, on a branch the session may push, decided as on GitHub: the run is
    /// looked up to see where it ran.
    async fn rerun(
        &self,
        session: &SessionContext,
        request: &HttpRequest,
        repo: &str,
        run: RunRef,
    ) -> Result<Decision> {
        let refuse = |why: &str| {
            Ok(Decision::deny(format!(
                "sloppod: {why}, so this re-run was refused. Sessions may re-run CI (`POST \
                 /api/v1/repos/<owner>/<name>/actions/runs/<id>/rerun`, or `/actions/jobs/<id>/rerun`) only on runs \
                 of branches they may push.\n"
            )))
        };
        if !git::may_rerun(session, repo) {
            return refuse(&format!("this session can't push to {repo}"));
        }
        // A form's fields are read as the query's are, `sudo` among them, and the route takes none.
        if has_body(request) {
            return refuse("a re-run takes no body");
        }
        let client = match self.acting_as(session, request, repo).await {
            Ok(Some(client)) => client,
            Ok(None) => return refuse(&format!("this session's grant of {repo} names no token")),
            Err(refusal) => return Ok(refusal),
        };
        let head = match tokio::time::timeout(LOOKUP_FOR, client.run_head(repo, run)).await {
            Ok(Ok(Some(head))) => head,
            Ok(Ok(None)) => return refuse(&format!("{repo} has no such CI run or job")),
            Ok(Err(e)) => return refuse(&format!("sloppod couldn't look the run up ({e})")),
            Err(_) => return refuse("looking the run up took too long"),
        };
        if head.branch.is_empty() {
            return refuse("sloppod can't tell which branch the run is of");
        }
        if let Some(why) = git::not_its_run(session, repo, &head.repo, &head.branch) {
            return refuse(&why);
        }
        audit(session, client.as_ref(), repo, request);
        tracing::info!(session = %session.session_id, %repo, ?run, branch = %head.branch, "re-running a CI run");
        Ok(with_token(client.api_authorization()))
    }
}

/// The branches a push updates, each with the commit it was at and the one it's set to.
fn landing(push: &Push) -> Vec<(String, String, String)> {
    push.refs
        .iter()
        .zip(&push.old)
        .zip(&push.new)
        .filter_map(|((name, old), new)| {
            let branch = name.strip_prefix("refs/heads/")?;
            Some((branch.to_owned(), old.clone(), new.clone()))
        })
        .collect()
}

fn unsure_of_merges(what: &str, why: &str) -> String {
    format!(
        "sloppod: couldn't make sure that nothing from `{what}` is set to merge by itself ({why}), which would merge new \
         commits unreviewed, so the push was refused. Try again in a while."
    )
}

fn clone_refusal(repo: &str) -> Decision {
    Decision::deny(format!("sloppod: {}\n", clone_instead(Some(repo))))
}

fn refused_write(session: &SessionContext, request: &HttpRequest) -> Decision {
    Decision::deny(proposal_hint(
        "Forgejo",
        &format!(
            "direct writes to {} are refused ({} {})",
            request.host,
            request.method,
            request.path_only()
        ),
        session,
    ))
}

#[async_trait]
impl RequestPolicy for ForgejoPolicy {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("forgejo")
    }

    /// None in every session: a Forgejo's host is a session's own.
    fn hosts(&self) -> Vec<String> {
        Vec::new()
    }

    fn session_hosts(&self, session: &SessionContext) -> Vec<String> {
        let mut hosts: Vec<String> = session
            .grants
            .iter()
            .filter(|g| g.capability == capability::REPO && g.param("credential").is_some())
            .filter_map(|g| RepoName::parse(g.param("repo")?)?.host)
            .map(str::to_ascii_lowercase)
            .collect();
        hosts.sort();
        hosts.dedup();
        hosts
    }

    async fn decide(&self, session: &SessionContext, request: &HttpRequest) -> Result<Decision> {
        let host = &request.host;
        if !self
            .session_hosts(session)
            .iter()
            .any(|h| h.eq_ignore_ascii_case(host))
        {
            return Ok(Decision::deny(format!(
                "sloppod: this session has no repository on {host}.\n"
            )));
        }
        if let Some(key) = refused_key(request) {
            return Ok(Decision::deny(format!(
                "sloppod: a request with `{key}` in its query is refused: sloppod says who the session acts as on \
                 {host}, and attaches the credential itself. Leave it out.\n"
            )));
        }
        let read = matches!(request.method.as_str(), "GET" | "HEAD");
        // The Forgejo reads a form in the body of any method like the query, `sudo` included.
        if read && has_body(request) {
            return Ok(Decision::deny(format!(
                "sloppod: a {} with a body is refused on {host}.\n",
                request.method
            )));
        }
        let segments = match request.segments() {
            Ok(segments) => segments,
            Err(e) => {
                return Ok(Decision::deny(format!(
                    "sloppod: {e}, so it could be read as another path and was refused.\n"
                )));
            }
        };
        if segments.first().is_some_and(|first| first == "api") {
            return self.api(session, request, &segments).await;
        }
        if read && let Some(repo) = web_file(host, &segments) {
            return Ok(clone_refusal(&repo));
        }
        if let Some(git) = GitRequest::parse(request) {
            let named = format!("{host}/{}", git.repo);
            let span = acting_span(&session.session_id, session.repo_credential(&named));
            return self.git(session, request, git).instrument(span).await;
        }
        if read {
            return Ok(anonymous());
        }
        if matches!(segments.as_slice(), [_, _, info, lfs, ..] if info == "info" && lfs == "lfs") {
            return Ok(Decision::deny(format!(
                "sloppod: Git LFS isn't available to sessions on {host}. Clone with `GIT_LFS_SKIP_SMUDGE=1` to get the \
                 repository with pointers in place of its LFS files.\n"
            )));
        }
        Ok(refused_write(session, request))
    }
}

#[cfg(test)]
mod tests;
