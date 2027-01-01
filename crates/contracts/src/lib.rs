//! Extension-point contracts (ADR 7).
//!
//! Every contract is a trait whose inputs and outputs are plain serde types, so an
//! implementation can later move behind a process boundary without changing callers.

use std::collections::BTreeMap;

use async_trait::async_trait;

/// A GitHub token for the tool store's installer (ADR 12), if it gets one: see
/// [`PlacementBackend::run_installer`].
pub type InstallerToken<'a> = std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod blob;
pub mod forge;
pub mod github;
pub mod sealer;

/// Describes an implementation of one or more extension points.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub name: String,
    pub version: String,
}

impl Manifest {
    pub fn builtin(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

#[derive(Debug, thiserror::Error, Serialize, Deserialize)]
#[error("{0}")]
pub struct Error(pub String);

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// One capability granted to a session (ADR 2), e.g. `repo` with `{repo, access, branch}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Grant {
    pub capability: String,
    #[serde(default)]
    pub params: Value,
    /// When it runs out (RFC 3339), if it does. Copies of it, e.g. a sub-session's, run out with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl Grant {
    pub fn new(capability: &str, params: Value) -> Self {
        Self {
            capability: capability.to_owned(),
            params,
            expires_at: None,
        }
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).and_then(Value::as_str)
    }

    /// Whether it has the session act as a person (ADR 29): it names a credential, and not one the user said is a
    /// bot's ([`BOT_ACCOUNT`], ADR 40). One that doesn't say whose account it is counts as a person's.
    pub fn as_person(&self) -> bool {
        self.param("credential").is_some() && self.param("account") != Some(BOT_ACCOUNT)
    }
}

/// Whose account a `forgejo` token is of, as the user said when adding it, in its config and in the `account` of the
/// repository grants that name it (ADR 40): a service's own, treated as the GitHub App is, or a person's, which has
/// ADR 29's rules for people's tokens.
pub const BOT_ACCOUNT: &str = "bot";
pub const PERSONAL_ACCOUNT: &str = "personal";

/// What a session is for: what its agent is told, and which tools and next steps it has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRole {
    /// The owner's own session, working on what they asked.
    #[default]
    Work,
    /// A session another one spawned for part of its work (ADR 27), with its parent's id.
    SubSession { parent: String },
    /// A reviewer of a proposal (ADR 24), with a read-only checkout.
    Review,
    /// The runtime's own small model calls (ADR 26), with no tools.
    Utility,
}

impl SessionRole {
    /// Whether it acts outside its pod (proposals, questions to the user, sub-sessions): work sessions and
    /// sub-sessions do, reviewers and utility sessions don't.
    pub fn acts(&self) -> bool {
        matches!(self, Self::Work | Self::SubSession { .. })
    }

    /// What to do about a repository the session can't push to, to follow a semicolon; none if there's nothing. Only
    /// a work session of its own can call `request_repository`; a sub-session works where its parent can push, so it
    /// asks through its report (ADR 27).
    pub fn repo_advice(&self) -> Option<&'static str> {
        match self {
            Self::Work => Some("ask for write access with the request_repository tool"),
            Self::SubSession { .. } => {
                Some("say in your report that you need it, and your parent session can request it")
            }
            Self::Review | Self::Utility => None,
        }
    }

    /// The end of a refusal for a repository the session can't push to: `; ` and [`Self::repo_advice`], or nothing.
    pub fn repo_next_step(&self) -> String {
        self.repo_advice()
            .map(|advice| format!("; {advice}"))
            .unwrap_or_default()
    }
}

/// What extension points know about the session they act for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionContext {
    pub session_id: String,
    /// The user the session belongs to; credentials are theirs (ADR 23).
    pub owner: String,
    pub grants: Vec<Grant>,
    #[serde(default)]
    pub role: SessionRole,
}

/// A repository grant: the repository and the session branch, the ref it pushes without asking. A repository whose
/// grant has the session name its own branches ([`NAMED_BRANCHES`]) has no session branch: it pushes only the branches
/// granted to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoGrant<'a> {
    pub repo: &'a str,
    pub branch: Option<&'a str>,
}

/// A repository grant's `branches` when the session names its own branches there, each one granted by a person (ADR
/// 2, 2026-12-10), rather than pushing its session branch (`session`, the default).
pub const NAMED_BRANCHES: &str = "named";

impl SessionContext {
    pub fn grant(&self, capability: &str) -> Option<&Grant> {
        self.grants.iter().find(|g| g.capability == capability)
    }

    pub fn has(&self, capability: &str) -> bool {
        self.grant(capability).is_some()
    }

    /// Every repository the session holds a grant for, at any access level.
    pub fn repos(&self) -> impl Iterator<Item = &str> {
        self.grants
            .iter()
            .filter(|g| g.capability == capability::REPO)
            .filter_map(|g| g.param("repo"))
    }

    /// The session's repository grants with `access`, each with its branch: one has none only where the session
    /// names its branches.
    fn repo_grants(&self, access: &str) -> impl Iterator<Item = RepoGrant<'_>> {
        self.grants
            .iter()
            .filter(move |g| g.capability == capability::REPO && g.param("access") == Some(access))
            .filter_map(|g| {
                let repo = g.param("repo")?;
                if g.param("branches") == Some(NAMED_BRANCHES) {
                    return Some(RepoGrant { repo, branch: None });
                }
                Some(RepoGrant {
                    repo,
                    branch: Some(g.param("branch")?),
                })
            })
    }

    /// Whether the session names its own branches on `repo` ([`NAMED_BRANCHES`]), by the grant that lets it push there.
    pub fn names_branches(&self, repo: &str) -> bool {
        self.writable_repo_for(repo)
            .is_some_and(|g| g.branch.is_none())
    }

    /// Repositories the session may push to, each with its session branch.
    pub fn writable_repos(&self) -> impl Iterator<Item = RepoGrant<'_>> {
        self.repo_grants(READ_WRITE)
    }

    /// The first repository the session may push to, if any.
    pub fn writable_repo(&self) -> Option<RepoGrant<'_>> {
        self.writable_repos().next()
    }

    /// The credential the session acts with on `repo` (ADR 29): one of the owner's GitHub or Forgejo tokens, by id, or
    /// none for the owner's GitHub App.
    pub fn repo_credential(&self, repo: &str) -> Option<&str> {
        self.repo_grant(repo)?.param("credential")
    }

    /// The session's grant of `repo`.
    fn repo_grant(&self, repo: &str) -> Option<&Grant> {
        self.grants
            .iter()
            .filter(|g| g.capability == capability::REPO)
            .find(|g| g.param("repo").is_some_and(|r| same_repo(r, repo)))
    }

    /// Whether the session's grant of `repo` covers `operation` ([`operation`]): every grant does unless it lists
    /// its `operations`.
    pub fn repo_covers(&self, repo: &str, operation: &str) -> bool {
        self.repo_grant(repo)
            .is_some_and(|g| match g.params.get("operations") {
                Some(serde_json::Value::Array(listed)) => {
                    listed.iter().any(|o| o.as_str() == Some(operation))
                }
                _ => true,
            })
    }

    /// Whether the session's grant of `repo` covers less than every operation, as a sub-session's inherited grant of a
    /// repository its parent acts on as the user does.
    pub fn repo_limited(&self, repo: &str) -> bool {
        self.repo_grant(repo).is_some() && !operation::ALL.iter().all(|o| self.repo_covers(repo, o))
    }

    /// Whose token the session acts with on `repo`, by login, a person's or a bot's; none for the GitHub App.
    pub fn repo_acting_as(&self, repo: &str) -> Option<&str> {
        self.repo_credential(repo)?;
        self.repo_grant(repo)?.param("as")
    }

    /// Whether the session acts on `repo` as a person ([`Grant::as_person`]), rather than as the GitHub App or a bot:
    /// what decides ADR 29's rules for people's tokens.
    pub fn repo_as_person(&self, repo: &str) -> bool {
        self.repo_grant(repo).is_some_and(Grant::as_person)
    }

    pub fn writable_repo_for(&self, repo: &str) -> Option<RepoGrant<'_>> {
        self.writable_repos().find(|g| same_repo(g.repo, repo))
    }

    /// A read-only grant of `repo` with the branch to check out, e.g. a review session's (ADR 24).
    pub fn readable_repo_for(&self, repo: &str) -> Option<RepoGrant<'_>> {
        self.repo_grants(READ_ONLY)
            .find(|g| g.branch.is_some() && same_repo(g.repo, repo))
    }
}

/// The built-in capability names a grant can have (ADR 2).
pub mod capability {
    /// Claude's API, with the owner's Claude account.
    pub const MODEL: &str = "model";
    /// Codex's API, with the owner's ChatGPT login.
    pub const CODEX: &str = "codex";
    /// GitHub's API and git.
    pub const GITHUB: &str = "github";
    /// Package registries and tool downloads, reached directly.
    pub const PACKAGES: &str = "packages";
    /// Reading the web (ADR 11): `GET` and `HEAD` to any public host through the session's listener, with no
    /// credential of sloppod's.
    pub const WEB_READ: &str = "web:read";
    /// Long-term memory (memini).
    pub const MEMORY: &str = "memory";
    /// Library documentation through a docs MCP server (Context7).
    pub const DOCS: &str = "docs";
    /// A repository: `{repo, access, branch?, branches?, commit?}`.
    pub const REPO: &str = "repo";
    /// One of the owner's work graphs (ADR 30): `{graph, name, level}`, level `read`, `track` or `plan`.
    pub const WORK: &str = "work";
    /// An Anthropic-compatible endpoint a session's model is on (#461): `{credentials}`, the endpoint credential.
    pub const ENDPOINT: &str = "endpoint";
    /// Starting sub-sessions of its own (ADR 27, #495). A top-level session has it when its owner turned it on; a
    /// sub-session only when its parent allowed it.
    pub const SUBSESSIONS: &str = "subsessions";
    /// Searching and reading the histories of the owner's other sessions (ADR 2, #506), on the repositories the
    /// reading session itself holds. A session's own history needs no grant. Work sessions have it by default; a
    /// sub-session only when its parent passed it on; reviewers and the runtime's own model calls never.
    pub const HISTORY: &str = "history";
    /// A branch the session may push besides its own (ADR 2, 2026-12-09), on a repository it can push to:
    /// `{repo, branch, force}`, and `{pull, title, author}` when it was asked for as an open pull request's head.
    /// `force` allows pushes that rewrite the branch's history; without it only fast-forwards go through.
    pub const BRANCH: &str = "branch";
    /// One host the session reaches directly, as it does the deployment's package hosts (ADR 11, 2026-12-10):
    /// `{host}`.
    pub const HOST: &str = "host";
    /// The Kubernetes API through the session's kube listener (ADR 2 and 11, 2026-12-10): `{level, namespaces}` or
    /// `{level, cluster: true}`, optionally `rules`, with what the runtime recorded when it checked the grant
    /// (`cluster_role`, `rules_hash`, `writes`, `warnings`).
    pub const KUBE: &str = "kube";
    /// A namespace of the session's own for its workloads (ADR 13, 2026-12-22): `{quota: {cpu, memory, storage,
    /// pods}}`, with what the runtime recorded when it checked the grant (`namespace`, `level`, `cluster_role`,
    /// `namespaces`, `own`), which its binding is made from as a `kube` grant's is.
    pub const NAMESPACE: &str = "namespace";
}

/// Whether two names are the same GitHub repository: GitHub's names are case-insensitive. Every comparison of
/// repository names goes through here.
pub fn same_repo(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The URL a session clones `repo` from: on its own forge when its name has a host (ADR 40), otherwise on the git host
/// `base` (`SLOPPOD_GIT_BASE`), GitHub's or a fake one an end-to-end test's mock serves. Every clone URL a session is
/// given is built here, so one place decides what a session's checkout comes from.
pub fn clone_url(base: &str, repo: &str) -> String {
    match forge::RepoName::parse(repo) {
        Some(hosted) if hosted.host.is_some() => format!("{}.git", hosted.url()),
        _ => format!("{}/{repo}.git", base.trim_end_matches('/')),
    }
}

/// Whether `repo` is shaped like a GitHub repository, `owner/name`, in the characters GitHub allows: safe to put in a
/// URL or a path as it is. A repository on another forge isn't one: [`forge::RepoName`] reads both.
pub fn is_repo_name(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let owner_ok = (1..=39).contains(&owner.len())
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let name_ok = (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    owner_ok && name_ok
}

/// The name in `repos` that is `wanted`, as written there (the canonical form, when `repos` came from GitHub).
pub fn find_repo<'a, S: AsRef<str> + ?Sized + 'a>(
    repos: impl IntoIterator<Item = &'a S>,
    wanted: &str,
) -> Option<&'a S> {
    repos.into_iter().find(|r| same_repo(r.as_ref(), wanted))
}

/// A repository name as written in a git URL path: `.git` is optional, and only one is stripped.
pub fn repo_from_git_path(name: &str) -> &str {
    name.strip_suffix(".git").unwrap_or(name)
}

/// A Kubernetes quantity of storage in bytes, e.g. `20Gi`, `10G`, `512Mi` or `1048576`; none for one it can't read.
/// Every reading of a volume size goes through here, whether it comes from the cluster or from a setting.
pub fn storage_bytes(quantity: &str) -> Option<u64> {
    let quantity = quantity.trim();
    let split = quantity
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(quantity.len());
    let (number, suffix) = quantity.split_at(split);
    let number: f64 = number.parse().ok()?;
    let factor: f64 = match suffix {
        "" => 1.0,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "Ki" => 1024.0,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        _ => return None,
    };
    Some((number * factor).round() as u64)
}

/// Bytes as a Kubernetes quantity, in the largest binary unit that holds them whole: `2Gi`, `1536Mi`.
pub fn quantity(bytes: u64) -> String {
    for (unit, shift) in [("Ti", 40), ("Gi", 30), ("Mi", 20), ("Ki", 10)] {
        if bytes > 0 && bytes.is_multiple_of(1 << shift) {
            return format!("{}{unit}", bytes >> shift);
        }
    }
    bytes.to_string()
}

/// A repository grant's `access`: read only, or read and push the session's branches (ADR 2).
pub const READ_ONLY: &str = "ro";
pub const READ_WRITE: &str = "rw";

/// What a repository grant covers (ADR 29's operations), in its `operations`; a grant without that list covers them all.
/// Only a sub-session's inherited grant of a repository its parent acts on as the user is narrowed, to reading and
/// pushing its own branches.
pub mod operation {
    /// Clone, fetch, and read through GitHub's API.
    pub const READ: &str = "read";
    /// Push the session's branches.
    pub const PUSH: &str = "push";
    /// Propose outward actions on the repository.
    pub const PROPOSE: &str = "propose";
    pub const ALL: &[&str] = &[READ, PUSH, PROPOSE];
}

/// One HTTP request leaving a session pod, as seen by the egress listener.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    pub host: String,
    /// Path including the query string.
    pub path: String,
    /// Header names are lowercase.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    /// The listener only forwards the start of large bodies.
    pub body_truncated: bool,
}

/// A request path that can't be read one way only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct BadPath(pub String);

/// A path's segments, percent-decoded: the one way a path is read wherever it decides anything. Empty segments are
/// dropped, as the egress listener merges repeated slashes. A `.` or `..` segment, written plainly or encoded, makes
/// the path refused rather than resolved, so nothing downstream can read it differently. A segment that decodes to
/// something with a `/` in it stays one segment (memini's namespaces are written so); a policy whose upstream might
/// split it refuses it itself.
pub fn path_segments(path: &str) -> std::result::Result<Vec<String>, BadPath> {
    segments_of(path, |raw| {
        percent_encoding::percent_decode_str(raw)
            .decode_utf8()
            .map_err(|_| BadPath(format!("{path} isn't valid UTF-8")))
    })
}

fn segments_of<'a>(
    path: &'a str,
    decode: impl Fn(&'a str) -> std::result::Result<std::borrow::Cow<'a, str>, BadPath>,
) -> std::result::Result<Vec<String>, BadPath> {
    let mut segments = Vec::new();
    for raw in path.split('/').filter(|s| !s.is_empty()) {
        let segment = decode(raw)?;
        if segment == "." || segment == ".." {
            return Err(BadPath(format!("{path} has a dot segment")));
        }
        segments.push(segment.into_owned());
    }
    Ok(segments)
}

/// Where a session pod's workspace volume is mounted.
pub const WORKSPACE: &str = "/workspace";

/// A file the agent names (ADR 34), as a path relative to the workspace root: the one way such a path is read, by the
/// runtime when a tool names it and by the supervisor when it opens it. `path` is absolute under [`WORKSPACE`] or
/// relative to `cwd`, the agent's working directory (itself absolute under it). Segments are split as
/// [`path_segments`] splits them, but not percent-decoded, since this names a file and not a URL. A dot segment is
/// refused rather than resolved. Where symlinks in the workspace lead is for the opener to confine.
pub fn workspace_path(path: &str, cwd: &str) -> std::result::Result<String, BadPath> {
    if path.is_empty() {
        return Err(BadPath("no path given".to_owned()));
    }
    if path.contains('\0') {
        return Err(BadPath(format!("{path:?} has a NUL byte in it")));
    }
    fn plain(raw: &str) -> std::result::Result<std::borrow::Cow<'_, str>, BadPath> {
        Ok(std::borrow::Cow::Borrowed(raw))
    }
    fn under(absolute: &str) -> std::result::Result<Vec<String>, BadPath> {
        let mut segments = segments_of(absolute, plain)?;
        if !absolute.starts_with('/')
            || segments.first().map(String::as_str) != Some(WORKSPACE.trim_start_matches('/'))
        {
            return Err(BadPath(format!(
                "{absolute} isn't in the workspace ({WORKSPACE})"
            )));
        }
        segments.remove(0);
        Ok(segments)
    }
    let segments = if path.starts_with('/') {
        under(path)?
    } else {
        let mut segments = under(cwd)?;
        segments.extend(segments_of(path, plain)?);
        segments
    };
    if segments.is_empty() {
        return Err(BadPath(format!(
            "{path} names the workspace itself, not a file in it"
        )));
    }
    Ok(segments.join("/"))
}

impl HttpRequest {
    /// The path's decoded segments; see [`path_segments`].
    pub fn segments(&self) -> std::result::Result<Vec<String>, BadPath> {
        path_segments(self.path_only())
    }

    pub fn path_only(&self) -> &str {
        self.path.split('?').next().unwrap_or_default()
    }

    pub fn query(&self) -> Option<&str> {
        self.path.split_once('?').map(|(_, q)| q)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Allow {
        set_headers: Vec<(String, String)>,
        remove_headers: Vec<String>,
    },
    Deny {
        status: u16,
        /// The response body, written so the agent knows what to do instead.
        message: String,
        /// Defaults to plain text; protocols like git need their own framing to show a message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        /// A refusal the agent is known to meet and get past, such as the Claude Code calls ADR 11 lists as
        /// tolerated: it isn't reported as `sloppod.egress.denied`, so that event keeps to the refusals worth a look.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        expected: bool,
    },
}

/// Headers a client could carry a credential in. A request through the authorizer never keeps them, whatever its policy
/// says: an intercepted service's credentials only ever come from the runtime.
pub const CLIENT_CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
];

/// Headers an authenticating proxy in front of a service uses to say who and where a request comes from. A
/// session's request the runtime sends on (`/servers`, `/memini`) never keeps them: the runtime's API takes the user
/// from one of them, and the runtime is where the request would come from. Any other `x-forwarded-` header is
/// dropped too, as are the deployment's own headers that say who a request is from (its user header, and the token's
/// header or cookie), whatever they're called.
pub const FORWARDING_HEADERS: &[&str] = &["forwarded", "x-real-ip"];

/// Whether `name` (lowercase, as `http` keeps names) is a forwarding header, or one of `identity`.
pub fn forwarding_header(name: &str, identity: &[String]) -> bool {
    FORWARDING_HEADERS.contains(&name)
        || name.starts_with("x-forwarded-")
        || identity.iter().any(|h| name.eq_ignore_ascii_case(h))
}

/// What an allowed request's headers become, for whatever applies the decision: the headers to remove (the client's
/// credentials and the ones the policy names, unless it sets them itself) and the headers to set.
pub fn header_ops(
    set_headers: Vec<(String, String)>,
    remove_headers: Vec<String>,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut remove: Vec<String> = CLIENT_CREDENTIAL_HEADERS
        .iter()
        .map(|h| (*h).to_owned())
        .chain(remove_headers.into_iter().map(|h| h.to_ascii_lowercase()))
        .filter(|h| !set_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(h)))
        .collect();
    remove.sort();
    remove.dedup();
    (set_headers, remove)
}

impl Decision {
    pub fn allow() -> Self {
        Self::Allow {
            set_headers: Vec::new(),
            remove_headers: Vec::new(),
        }
    }

    pub fn allow_with(set_headers: Vec<(String, String)>, remove_headers: Vec<String>) -> Self {
        Self::Allow {
            set_headers,
            remove_headers,
        }
    }

    pub fn deny(message: impl Into<String>) -> Self {
        Self::Deny {
            status: 403,
            message: message.into(),
            content_type: None,
            expected: false,
        }
    }

    /// [`Decision::deny`], for a refusal the agent is known to meet and get past.
    pub fn deny_expected(message: impl Into<String>) -> Self {
        Self::Deny {
            status: 403,
            message: message.into(),
            content_type: None,
            expected: true,
        }
    }
}

/// Decides requests to one service and says which credential to attach (ADR 11).
#[async_trait]
pub trait RequestPolicy: Send + Sync {
    fn manifest(&self) -> Manifest;
    /// Hosts this policy decides for. Traffic to them is redirected to the listener.
    fn hosts(&self) -> Vec<String>;
    /// The hosts it decides for in one session, lowercase: [`RequestPolicy::hosts`] unless the session's own grants
    /// name them (ADR 40). They have to come from the session alone, since its egress and the authorizer each ask.
    fn session_hosts(&self, _session: &SessionContext) -> Vec<String> {
        self.hosts()
    }
    async fn decide(&self, session: &SessionContext, request: &HttpRequest) -> Result<Decision>;
}

/// A model an endpoint provider offers (#461): `value` is how it's chosen, `endpoint:<location>:<model>`, `name` how
/// it's shown, `model` its name at the endpoint, and `info` what's known of it (context size, function calling).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OfferedModel {
    pub value: String,
    pub name: String,
    pub model: String,
    #[serde(default)]
    pub info: Value,
}

/// Where a session's model requests go, and the key they carry.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelTarget {
    /// The Messages API's base URL.
    pub base_url: String,
    pub key: String,
    /// The key's stable identity, for the spend kept per key: a session's own key has one per session and endpoint (a
    /// LiteLLM virtual key), a shared one, one for all (an endpoint credential's).
    #[serde(default)]
    pub key_id: String,
    /// What shares the key, by name, when several sessions do (an endpoint credential); `None` when it's the
    /// session's own.
    #[serde(default)]
    pub shared: Option<String>,
}

/// Leaves the key out, so logging one can't leak it.
impl std::fmt::Debug for ModelTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelTarget")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// Offers models of Anthropic-compatible endpoints and gives sessions on them their way in (#461): the owner's own
/// endpoints, or the proxies the LiteLLM operator runs. Each names its endpoints by locations only it owns, the middle
/// part of a model's id; the session's `endpoint` grant carries the location and whatever else the provider needs.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn manifest(&self) -> Manifest;
    /// Whether an endpoint location is one of this provider's.
    fn owns(&self, location: &str) -> bool;
    /// The models it offers the owner.
    async fn models(&self, owner: &str) -> Result<Vec<OfferedModel>>;
    /// The `endpoint` grant's params for a session of the owner's on `model` (its name at `location`), or why it
    /// can't be had.
    async fn grant(
        &self,
        owner: &str,
        location: &str,
        model: &str,
    ) -> Result<std::result::Result<Value, String>>;
    /// Makes ready what a session's grant needs before its agent's first request, e.g. a key minted for it. Called
    /// whenever the session is placed, so it has to do nothing when it's ready already.
    async fn provision(&self, _session: &SessionContext, _grant: &Grant) -> Result<()> {
        Ok(())
    }
    /// Where a session's requests go, and with which key, by its grant; `None` when the endpoint or key is gone.
    async fn target(&self, session: &SessionContext, grant: &Grant) -> Result<Option<ModelTarget>>;
    /// Removes what `provision` made, once the session doesn't need it any more: it moved off the model, stopped
    /// or was purged.
    async fn release(&self, _session_id: &str, _grant: &Grant) -> Result<()> {
        Ok(())
    }
    /// Removes what it made for sessions that no longer hold it: `keep` is every session's endpoint grant that's still
    /// held, by session id. A backstop for releases that failed.
    async fn sweep(&self, _keep: &[(String, Grant)]) -> Result<()> {
        Ok(())
    }
}

/// An MCP server a definition source offers (ADR 2, #405), for an owner to add as a definition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OfferedServer {
    /// How the source names it, which it alone owns (the first part says which source): what a definition records to
    /// follow it, and what `resolve` takes.
    pub reference: String,
    pub name: String,
    /// What kind of object it comes from in the source's terms, e.g. `MCPServer`, and which object (`namespace/name`).
    pub kind: String,
    pub object: String,
    /// Where it can be reached now; empty while it has none yet.
    pub url: String,
    /// Whether its source says it's up (or, for a declaration with nothing running, usable).
    pub available: bool,
    /// Names of the headers a credential for it will carry, e.g. one an operator's server takes from a Secret.
    #[serde(default)]
    pub headers: Vec<String>,
}

/// A source's current word on a server a definition follows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerState {
    pub url: String,
    pub available: bool,
}

/// Offers MCP servers that owners add as definitions (ADR 2, #405): an operator's resources, or a catalog. Each names
/// its servers by references only it owns; the core lists what every source offers and never knows which it has.
#[async_trait]
pub trait DefinitionSource: Send + Sync {
    fn manifest(&self) -> Manifest;
    /// Whether a server reference is one of this source's.
    fn owns(&self, reference: &str) -> bool;
    /// The servers it offers, the same for every user.
    async fn servers(&self) -> Result<Vec<OfferedServer>>;
    /// Where a server is now and whether it's available, by reference; `None` when it's gone.
    async fn resolve(&self, reference: &str) -> Result<Option<ServerState>>;
}

/// What a placement backend needs to run one session pod.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacementSpec {
    pub session_id: String,
    pub image: String,
    pub labels: BTreeMap<String, String>,
    pub env: Vec<(String, String)>,
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub storage_size: String,
    pub storage_class: Option<String>,
    /// The session whose workspace this session's volume starts as a copy of (#478). The backend clones that
    /// session's volume into this one, or gives it a fresh one where it can't.
    pub clone_from: Option<String>,
}

/// Creates and deletes session pods (ADR 16).
#[async_trait]
pub trait PlacementBackend: Send + Sync {
    fn manifest(&self) -> Manifest;
    /// Creates or updates the session's pod and volume, and runs the pod if it was suspended.
    async fn ensure(&self, spec: &PlacementSpec) -> Result<()>;
    /// Whether the backend holds nothing for the session any more, as the cluster says now rather than from a cache
    /// (#478): what placing a session again after removing it waits for, since a placement applied to an object
    /// that's still being deleted goes with it. False by default, for a backend that can't tell.
    async fn removed(&self, _session_id: &str) -> Result<bool> {
        Ok(false)
    }
    /// Whether a session's workspace can start as a copy of `from`'s right now: that session's volume is there to
    /// copy, and this backend copies workspaces at all (#478). False by default, so a backend that can't says so
    /// rather than quietly starting a fresh one.
    async fn can_copy_workspace(&self, _from: &str) -> Result<bool> {
        Ok(false)
    }
    /// Ends the session's pod and keeps its volume, for a parked session (ADR 5); `ensure` brings it back.
    async fn suspend(&self, session_id: &str) -> Result<()>;
    /// Ends the session's pod so that a new one starts from the current spec, keeping its volume; e.g. to move a
    /// running session onto a new image.
    async fn replace_pod(&self, session_id: &str) -> Result<()>;
    async fn delete(&self, session_id: &str) -> Result<()>;
    /// The session pods the cluster can't place now, and why, from what the backend last saw. None by default, for
    /// a backend that can't tell.
    fn unschedulable(&self) -> Vec<Unschedulable> {
        Vec::new()
    }
    /// Whether the session still has a pod, running or on its way out. False by default, for a backend that can't
    /// tell.
    fn has_pod(&self, _session_id: &str) -> bool {
        false
    }
    /// Whether the session has no pod, running or terminating, as the cluster says now rather than from a cache: what
    /// removing a pod's network fence waits for (#455). False by default, for a backend that can't tell, so nothing
    /// relying on it goes ahead.
    async fn pod_gone(&self, _session_id: &str) -> Result<bool> {
        Ok(false)
    }
    /// The sessions it holds objects for (pods, volumes), from the cluster, whether or not their sessions still exist:
    /// what a sweep checks for leftovers (#455). None by default, for a backend that can't list them.
    async fn sessions(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// The sessions whose pod it's set to run (placed and not suspended, nor being removed), as the cluster says now
    /// rather than from a cache: what reconciling compares with the sessions that should have a pod (#71). `None` by
    /// default, for a backend that can't tell, so no pod is put back or suspended on its word.
    async fn running(&self) -> Result<Option<Vec<String>>> {
        Ok(None)
    }
    /// The volumes it holds in the cluster for sessions, whatever becomes of their sessions: what Settings → Storage
    /// accounts for. None by default, for a backend that can't list them.
    async fn volumes(&self) -> Result<Vec<Volume>> {
        Ok(Vec::new())
    }
    /// The session's workspace volume as the cluster has it right now, for deciding whether to grow it (#479), told
    /// apart from the cached list [`volumes`](Self::volumes) returns. None by default, for a backend that can't tell,
    /// and for a session whose volume is gone.
    async fn volume(&self, _session_id: &str) -> Result<Option<Volume>> {
        Ok(None)
    }
    /// Asks the cluster to grow the session's workspace volume to `size` bytes (#479). The storage class has to allow
    /// expansion (`allowVolumeExpansion`); an error otherwise, or when the cluster wouldn't take it. Not supported by
    /// default, so a backend that can't grow its volumes says so rather than silently doing nothing.
    async fn grow_volume(&self, _session_id: &str, _size: u64) -> Result<()> {
        Err(Error::new(
            "growing a session's volume isn't supported by this placement backend",
        ))
    }
    /// Asks the cluster to resize the session's running pod in place to `bytes` of memory, request and limit together
    /// (ADR 39). `TooBig` when the cluster refuses it as more than the pod's node could ever have. An error for
    /// anything else that refuses it, and by default, for a backend that can't resize pods.
    async fn resize_memory(&self, _session_id: &str, _bytes: u64) -> Result<ResizeAsked> {
        Err(Error::new(
            "resizing a session's pod isn't supported by this placement backend",
        ))
    }
    /// Deletes one session pod by `name`, gracefully, only if it's still the pod with `uid` and, given
    /// `resource_version`, unchanged since then (ADR 39): a move ends the pod it decided about and no other. Says
    /// whether it did; false when that pod is gone or has changed (e.g. was bound to a node since). Not supported by
    /// default.
    async fn delete_pod(
        &self,
        _name: &str,
        _uid: &str,
        _resource_version: Option<&str>,
    ) -> Result<bool> {
        Err(Error::new(
            "deleting one session pod isn't supported by this placement backend",
        ))
    }
    /// Whether the session's workspace volume can follow its pod to another node (ADR 39): bound to a volume that
    /// isn't tied to a node, as network block storage is and local-path isn't. A pod is only moved for memory where it
    /// can. False by default, for a backend that can't tell.
    async fn volume_follows(&self, _session_id: &str) -> Result<bool> {
        Ok(false)
    }
    /// Runs the tool store's installer (ADR 12) on `job` (its JSON), in a pod of its own that alone mounts the store
    /// read-write, and gives the answer it printed (JSON). Its GitHub calls carry the token `github_token` gives, if it
    /// gives one, which the backend awaits just before it starts the installer, so the token's lifetime goes to the
    /// installer, and keeps out of the installer's spec. The caller runs one at a time across the runtime's replicas.
    /// Not supported by default, for a backend without a tool store.
    async fn run_installer(&self, _job: &str, _github_token: InstallerToken<'_>) -> Result<String> {
        Err(Error::new("this placement backend has no tool store"))
    }
}

/// What came of asking for a session pod's memory to be resized (ADR 39).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResizeAsked {
    /// The cluster took it; the kubelet applies it, or says why it can't.
    Asked,
    /// Refused as more than the node could ever have, in the cluster's words.
    TooBig(String),
}

/// A volume the placement backend holds for a session, as the cluster has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Its name in the cluster, e.g. a PersistentVolumeClaim's.
    pub name: String,
    /// The session it's for, by its name; none when it doesn't say.
    pub session_id: Option<String>,
    /// What the cluster has provisioned, in bytes; none when it doesn't say. Below [`requested`](Self::requested)
    /// while an expansion is on its way (#479).
    pub capacity: Option<u64>,
    /// What it asks for, in bytes; none when it doesn't say. More than `capacity` while an expansion is under way.
    pub requested: Option<u64>,
    /// Whether it says a resize is under way in so many words, e.g. a claim waiting for its pod to be restarted
    /// before the filesystem can catch up (`FileSystemResizePending`) (#479).
    pub resizing: bool,
}

impl Volume {
    /// How big it is, in bytes: what it asks for, or what's provisioned; none when neither says. What to measure a
    /// session's use against and to grow from, since a claim that's been asked for more is on its way there.
    pub fn size(&self) -> Option<u64> {
        self.requested.or(self.capacity)
    }

    /// Whether an expansion is already under way, so asking for another would be too early (#479). The cluster may
    /// still be provisioning what was asked for, or may be waiting for the pod to be restarted to finish it.
    pub fn growing(&self) -> bool {
        self.resizing
            || matches!((self.capacity, self.requested), (Some(capacity), Some(requested)) if capacity < requested)
    }
}

/// A session's pod the cluster can't place, as the placement backend sees it (#454).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unschedulable {
    pub session_id: String,
    /// The scheduler's own words, e.g. `0/4 nodes are available: 4 Insufficient memory.`
    pub message: String,
    /// What there isn't enough of when lack of room is why (e.g. `memory`, `cpu`); empty for any other reason, such
    /// as a taint or an affinity, a volume that can't attach, or a quota.
    pub short_of: Vec<String>,
    /// How long it has been unschedulable.
    pub pending_for: std::time::Duration,
}

/// A session's egress: hosts redirected to the authorizing listener, and hosts reachable directly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EgressSpec {
    pub session_id: String,
    pub pod_labels: BTreeMap<String, String>,
    pub intercepted_hosts: Vec<String>,
    pub direct_hosts: Vec<String>,
    /// Hosts redirected to the listener only for links the user sent the session (#507), not already among the others:
    /// the listener's certificate has to cover them as well.
    #[serde(default)]
    pub linked_hosts: Vec<String>,
    /// The session holds live Kubernetes access with its bindings made: its policy redirects the API server to a kube
    /// listener of its own (ADR 11, 2026-12-10).
    #[serde(default)]
    pub kube: bool,
    /// Which kube listener: its name changes with the session's Kubernetes access, so a stream opened under what it had
    /// before can't carry on through the listener written for what it has now.
    #[serde(default)]
    pub kube_epoch: String,
    /// The session holds `web:read` (ADR 11): it may look up any name, and every address outside the cluster on
    /// ports 443 and 80 goes through its listener.
    #[serde(default)]
    pub web_read: bool,
    /// The session's own namespace, where it holds one (ADR 13, 2026-12-22): its pod reaches the pods there.
    #[serde(default)]
    pub workload_namespace: Option<String>,
}

/// Applies egress to the data plane, e.g. Cilium (ADR 11).
#[async_trait]
pub trait Enforcer: Send + Sync {
    fn manifest(&self) -> Manifest;
    async fn apply(&self, egress: &EgressSpec) -> Result<()>;
    /// For a session whose pod is stopping: its pod is denied all egress but its link to the runtime, and what it
    /// held for it is freed.
    /// `apply` restores it.
    async fn release(&self, session_id: &str, pod_labels: &BTreeMap<String, String>) -> Result<()>;
    async fn remove(&self, session_id: &str) -> Result<()>;
    /// Deletes the session's kube listener, which stops every stream of its to the API server that's open (ADR 11,
    /// 2026-12-10). The next [`apply`](Self::apply) writes it again if the session still holds Kubernetes access.
    async fn cut_kube(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
    /// Writes the network policy of a session's own namespace (ADR 13, 2026-12-22): ingress only from its own pods and
    /// the session's pod (`pod_labels` in the runtime's namespace), egress only to its own pods and cluster DNS. It goes
    /// with the namespace. An enforcer that can't fence one refuses, so no namespace is left open.
    async fn fence_namespace(
        &self,
        _namespace: &str,
        _pod_labels: &BTreeMap<String, String>,
    ) -> Result<()> {
        Err(Error::new(
            "this enforcer can't fence a session's own namespace",
        ))
    }
    /// The sessions whose egress is in force as [`apply`](Self::apply) left it (not released, nothing of it
    /// missing), as the cluster says now: what reconciling compares with the sessions that should have it (#71).
    /// `None` by default, for an enforcer that can't tell, so nothing is applied again on its word.
    async fn in_force(&self) -> Result<Option<Vec<String>>> {
        Ok(None)
    }
    /// The sessions it holds objects for (policies, listeners), as [`PlacementBackend::sessions`].
    async fn sessions(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// A file the supervisor writes before starting the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentFile {
    pub path: String,
    pub content: String,
    /// Replace an existing file; otherwise only write it when missing.
    pub overwrite: bool,
}

/// Everything about a session an agent adapter may use to configure the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentContext {
    pub session: SessionContext,
    pub workdir: String,
    /// The repository the session is about, checked out at `repo_dir`.
    pub repo: Option<String>,
    /// Where the agent works: the checkout, or an empty directory for sessions without a repository.
    pub repo_dir: String,
    /// Where other repositories the session can push to are cloned, as `<repos_dir>/<owner>/<name>`.
    pub repos_dir: String,
    /// The runtime's MCP endpoint for this session's tools.
    pub tools_url: String,
    /// Where the pod reaches the runtime's endpoints: the supervisor's local proxy, or the runtime itself.
    #[serde(default)]
    pub endpoints: String,
    pub instructions: Option<String>,
    pub model: Option<String>,
    /// Where the agent's model is served when it's an endpoint's rather than its own provider's (#461).
    #[serde(default)]
    pub inference: Option<InferenceContext>,
    pub memory: Option<MemoryContext>,
    /// What the session is told about the work graph it's granted and the items it's linked to (ADR 30).
    #[serde(default)]
    pub work: Option<String>,
    /// Where the agent sends its OpenTelemetry, when the deployment collects any (#487).
    #[serde(default)]
    pub telemetry: Option<TelemetryContext>,
    /// Whether the agent can ask for more memory for its pod (`request_memory`, ADR 39).
    #[serde(default)]
    pub request_memory: bool,
}

/// An Anthropic-compatible endpoint the agent's model is on, reached through the runtime, which attaches its key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InferenceContext {
    /// The Messages API's base URL, under the runtime's endpoints.
    pub base_url: String,
    /// The model's name at the endpoint.
    pub model: String,
    /// Its context window in tokens, when the endpoint's provider knows it.
    #[serde(default)]
    pub context_window: Option<u64>,
}

/// OTLP/HTTP endpoints for the signals the deployment collects, under the runtime's endpoints, which forwards them on
/// (#487); a signal that isn't collected has none. Prompts, responses and tool input are never exported.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetryContext {
    pub metrics: Option<String>,
    pub logs: Option<String>,
    pub traces: Option<String>,
    /// Resource attributes naming the session, its owner, parent, kind, agent, model and work items.
    pub resource: Vec<(String, String)>,
}

impl TelemetryContext {
    /// [`Self::resource`] as `OTEL_RESOURCE_ATTRIBUTES`: `key=value` pairs separated by commas, each value
    /// percent-encoded outside the characters W3C Baggage allows unencoded, and `%` and `=` as well.
    pub fn resource_attributes(&self) -> String {
        self.resource
            .iter()
            .map(|(key, value)| {
                let mut encoded = String::new();
                for byte in value.bytes() {
                    match byte {
                        b'!'
                        | b'#'
                        | b'$'
                        | b'&'..=b'+'
                        | b'-'..=b':'
                        | b'<'
                        | b'>'..=b'['
                        | b']'..=b'~' => encoded.push(byte as char),
                        _ => encoded.push_str(&format!("%{byte:02X}")),
                    }
                }
                format!("{key}={encoded}")
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryContext {
    pub base_url: String,
    pub namespace: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentLaunch {
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub files: Vec<AgentFile>,
    /// Where the agent keeps its native transcript, synced as an opaque blob (ADR 1).
    pub transcript_dir: String,
    /// Params for ACP `session/new`, without `cwd`.
    pub new_session: Value,
    /// Params for ACP `session/load`, without `cwd` and `sessionId`.
    pub load_session: Value,
    /// ACP client capabilities the runtime announces.
    pub client_capabilities: Value,
    /// The ACP session mode to switch to after creating or loading a session.
    pub mode: Option<String>,
}

/// Starts an agent in a session pod; the agent then speaks ACP over stdio (ADR 9).
pub trait AgentAdapter: Send + Sync {
    fn manifest(&self) -> Manifest;
    /// The name sessions pick this agent by, e.g. `claude-code`.
    fn agent(&self) -> String;
    /// The credential its model needs from the session's owner.
    fn credential(&self) -> NeededCredential;
    /// The capability a session needs for its model requests, e.g. `model`.
    fn inference_capability(&self) -> String;
    /// The model sub-sessions run on unless the user or the parent says otherwise: a cheaper one than the agent's
    /// default, if it offers one (#283). `None` leaves them on their parent's model.
    fn sub_session_model(&self) -> Option<String> {
        None
    }
    /// Whether it can run on an Anthropic-compatible endpoint's model (#461), given an [`InferenceContext`].
    fn takes_endpoints(&self) -> bool {
        false
    }
    fn launch(&self, context: &AgentContext) -> AgentLaunch;
    /// Where it loads skills in the Agent Skills format from (#403): a directory it reads each `<name>/SKILL.md` of.
    /// The supervisor writes the owner's skills there at every start. `None` for an agent that doesn't load skills:
    /// its sessions go without them, and Settings says so by each skill.
    fn skills_dir(&self, _workdir: &str) -> Option<String> {
        None
    }
    /// Why it can't take `skill`, when there's something about it the agent can't load: its sessions go without it,
    /// and Settings says why by the skill.
    fn refuses_skill(&self, _skill: &Skill) -> Option<String> {
        None
    }
    /// How much of a metric its OpenTelemetry export (#487) the runtime passes on to the deployment's store, by the
    /// metric's name: all of it unless the agent exports more than is worth keeping a series of per session.
    fn exported_metric(&self, _name: &str) -> MetricExport {
        MetricExport::Whole
    }
}

/// What the runtime passes on of one of an agent's metrics ([`AgentAdapter::exported_metric`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricExport {
    Whole,
    /// A histogram's sum and count without its buckets, each of which a store keeps as a series of its own: an
    /// explicit histogram keeps one bucket, `+Inf`, holding its count, and an exponential one becomes an explicit one
    /// cut the same way. Other metrics whole.
    Totals,
    Dropped,
}

/// A skill in the open Agent Skills format (#403): the files of a directory named after it, `SKILL.md` among them,
/// whose frontmatter gives its name and description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub files: Vec<SkillFile>,
}

/// A file of a skill, by its path in the skill's directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFile {
    pub path: String,
    pub content: Vec<u8>,
    pub executable: bool,
}

/// A tool the agent gets for creating proposals of one kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// The credential an agent's model needs from a session's owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeededCredential {
    /// The credential kind, e.g. `claude`.
    pub kind: String,
    /// What to call it when it's missing, e.g. "a Claude account".
    pub name: String,
}

/// The change a reviewer looks at for a proposal (ADR 24): commits on a branch of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSubject {
    pub repo: String,
    pub base: String,
    pub head: String,
    pub head_sha: String,
    pub title: String,
    pub body: String,
    /// Whether someone decides from the title and body, so they have to describe the change and are reviewed with
    /// it. A code review's only say what the author wants looked at.
    pub describes_change: bool,
    /// The code at `head_sha` as it is, not a change: `base` is empty (#344).
    pub whole: bool,
}

/// How an undecided proposal moved with what it was prepared against, without its author: say, a pull request whose
/// base branch merged and was deleted, now on the branch that one merged into (#141).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followed {
    /// The payload prepared again (`prepare`) on what moved.
    pub payload: Value,
    /// What happened, for its author and reviewer.
    pub note: String,
    /// Whether the change in `payload`, at the commits it pins, is still the one that was reviewed, so a review it
    /// passed holds.
    pub same_change: bool,
    /// What conflicts, when what it moved onto doesn't merge cleanly with it: then it can't open as it is (#535).
    pub conflict: Option<String>,
    /// Why it can't be prepared again as its branches are now, when that's for its author to fix: say, a stack whose
    /// lower branch moved before the ones above it were restacked. Until then it's held from the user.
    pub held: Option<String>,
}

/// An undecided proposal prepared again on where what it pins is now (`ProposalKind::prepare_again`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repinned {
    Pinned(Value),
    /// Why it can't be pinned as things are now, when that's for its author to fix, as `Followed::held`.
    Held(String),
}

/// An outward action the agent can propose and a human approves (ADR 3).
#[async_trait]
pub trait ProposalKind: Send + Sync {
    fn manifest(&self) -> Manifest;
    fn kind(&self) -> String;
    /// A short description of a proposal for notices, e.g. `pull request "Fix the build"`.
    fn summary(&self, payload: &Value) -> String;
    fn tool(&self) -> ToolSpec;
    /// Validates the agent's arguments and returns the payload a human reviews.
    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value>;
    /// Prepares an undecided proposal again from its payload, once what it pins moved (say, its author pushed). By
    /// default `prepare`; a kind that can tell what its author has to fix from the same look says so with `Held`.
    async fn prepare_again(&self, session: &SessionContext, payload: Value) -> Result<Repinned> {
        Ok(Repinned::Pinned(self.prepare(session, payload).await?))
    }
    /// What the agent should know about a proposal it just made, added to the tool's reply.
    fn proposed_note(&self, _payload: &Value) -> Option<String> {
        None
    }
    /// Extra material for review, e.g. a diff.
    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value>;
    /// What a proposal acts on, for matching standing approvals against it, e.g. a repository as `owner/name`.
    fn target(&self, _payload: &Value) -> Option<String> {
        None
    }
    /// What a review session reviews for a proposal (ADR 24); `None` for kinds that aren't reviewed.
    fn review_subject(&self, _payload: &Value) -> Option<ReviewSubject> {
        None
    }
    /// Whether carrying it out acts outside sloppod. One that doesn't, like a sub-session's report to its parent, is
    /// carried out by the runtime once its review is over, without waiting for a person (ADR 27).
    fn outward(&self) -> bool {
        true
    }
    /// Whether a standing approval may approve it. A kind whose approval picks something only a person should, like
    /// which of their credentials a session acts as, says no: its proposals always wait for one.
    fn standing_approvable(&self) -> bool {
        true
    }
    /// Whether a standing approval may approve this proposal, for a kind where that depends on the change: one that
    /// says no waits for a person, though its kind is approvable.
    fn standing_approves(&self, _payload: &Value) -> bool {
        true
    }
    /// The files a proposal's change touches, for a standing approval that leaves paths out: one touching any of them
    /// waits for a person. `None` for a kind that changes no files.
    async fn touched_paths(
        &self,
        _session: &SessionContext,
        _payload: &Value,
    ) -> Result<Option<Vec<String>>> {
        Ok(None)
    }
    /// Whether a later proposal of the same change can carry its review over (#247), like a sub-session's report,
    /// whose branch its parent then proposes: its reviewer is kept, parked, once it passes, instead of deleted.
    fn reviewed_again(&self) -> bool {
        false
    }
    /// Whether it asks for a review and nothing else, like a session's request for a second opinion on a branch: it's
    /// always reviewed, and once the review is over there's nothing to carry out. Only for kinds that aren't outward.
    fn is_review(&self) -> bool {
        false
    }
    /// Follows what an undecided proposal was prepared against when that changed by itself; `None` while nothing
    /// moved. The runtime asks before every later review round, and now and then while a proposal waits.
    async fn follow(
        &self,
        _session: &SessionContext,
        _payload: &Value,
    ) -> Result<Option<Followed>> {
        Ok(None)
    }
    /// What conflicts, when an undecided proposal's change no longer merges cleanly into what it's proposed onto,
    /// e.g. a pull request whose base moved on under it: one that can't open cleanly is withdrawn (#535). `None`
    /// while it merges, or can't conflict. The runtime asks now and then while a proposal is undecided.
    async fn conflict(
        &self,
        _session: &SessionContext,
        _payload: &Value,
    ) -> Result<Option<String>> {
        Ok(None)
    }
    /// Why an undecided proposal can't be carried out as it would be approved any more, once what it acts on changed
    /// under it: say, a mark on a work item whose description changed since, or a pull request to set to merge that
    /// merged or was closed. Such a proposal is
    /// withdrawn and its author told, rather than shown to the user certain to fail. `None` while it still holds. The
    /// runtime asks when what it acts on changes, at approval, and now and then while it's undecided.
    async fn stale(&self, _session: &SessionContext, _payload: &Value) -> Result<Option<String>> {
        Ok(None)
    }
    /// Checks the target a standing approval for this kind names (`None`: it covers every target). By default a
    /// repository as `owner/name`, or none.
    fn standing_target(&self, target: Option<&str>) -> Result<()> {
        match target {
            Some(target)
                if target.split('/').count() != 2 && forge::RepoName::parse(target).is_none() =>
            {
                Err(Error::new("give the target repository as owner/name"))
            }
            _ => Ok(()),
        }
    }
    /// Applies the reviewer's edits, sent along with the approval, to the payload.
    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        match edits.as_object() {
            Some(edits) if !edits.is_empty() => {
                Err(Error::new("this kind of proposal can't be edited"))
            }
            _ => Ok(payload.clone()),
        }
    }
    /// Runs the approved action with the runtime's credentials. It runs once per proposal; an attempt cut off before
    /// its outcome was recorded is followed by `reconcile`, so what it does outside sloppod should be recognisable as
    /// this proposal's, e.g. by marking it with the id.
    async fn execute(
        &self,
        session: &SessionContext,
        proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value>;
    /// Carries the proposal out after an attempt whose outcome isn't known (ADR 38): the runtime that made it was
    /// lost, and its requests may still land. By default `execute` again, for a kind whose effects can't happen twice
    /// (GitHub refuses a second pull request for the same branches; a grant is kept with the proposal's id). A kind
    /// whose creates GitHub would repeat, like an issue or a comment, creates nothing: it records what it finds
    /// carrying its mark, and fails the rest as "may have been carried out; check", for the user to decide.
    async fn reconcile(
        &self,
        session: &SessionContext,
        proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        self.execute(session, proposal, payload).await
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn reads_storage_quantities() {
        assert_eq!(storage_bytes("20Gi"), Some(20 * 1024 * 1024 * 1024));
        assert_eq!(storage_bytes("10G"), Some(10_000_000_000));
        assert_eq!(storage_bytes("1.5Gi"), Some(1_610_612_736));
        assert_eq!(storage_bytes("1048576"), Some(1_048_576));
        assert_eq!(storage_bytes(" 512Mi "), Some(512 * 1024 * 1024));
        assert_eq!(storage_bytes("lots"), None);
        assert_eq!(storage_bytes("20GiB"), None);
    }

    #[test]
    fn writes_bytes_in_the_largest_whole_unit() {
        assert_eq!(quantity(2 << 30), "2Gi");
        assert_eq!(quantity(1536 << 20), "1536Mi");
        assert_eq!(quantity(1000), "1000");
        assert_eq!(quantity(0), "0");
        for bytes in [1 << 30, 3 << 20, 4097] {
            assert_eq!(storage_bytes(&quantity(bytes)), Some(bytes));
        }
    }

    #[test]
    fn a_volume_is_as_big_as_it_asks_for_and_grows_until_the_cluster_catches_up() {
        let settled = |capacity: u64| Volume {
            name: "workdir-sloppod-1".into(),
            session_id: Some("1".into()),
            capacity: Some(capacity),
            requested: Some(capacity),
            resizing: false,
        };
        assert_eq!(settled(20 << 30).size(), Some(20 << 30));
        assert!(!settled(20 << 30).growing());

        // Asked for more than it has: its size is what it's becoming, and it's growing meanwhile.
        let growing = Volume {
            requested: Some(30 << 30),
            ..settled(20 << 30)
        };
        assert_eq!(growing.size(), Some(30 << 30));
        assert!(growing.growing());

        // Waiting for the pod to be restarted to finish an expansion it has already been given.
        let waiting = Volume {
            resizing: true,
            ..settled(30 << 30)
        };
        assert!(waiting.growing());

        // A claim the cluster hasn't said anything about yet.
        let quiet = Volume {
            capacity: None,
            requested: None,
            resizing: false,
            ..settled(0)
        };
        assert_eq!(quiet.size(), None);
        assert!(!quiet.growing());
    }
}

#[cfg(test)]
mod repo_tests {
    use super::*;

    #[test]
    fn repository_names_have_github_s_shape() {
        assert!(is_repo_name("bo0tzz/sloppod"));
        assert!(is_repo_name("a-b/c.d_e"));
        for bad in [
            "sloppod", "a/b/c", "a/..", "../b", "a/", "/b", "a b/c", "a/b?x", "a/b#", "a_b/c",
        ] {
            assert!(!is_repo_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_clone_url_is_the_repository_on_the_deployments_git_host() {
        assert_eq!(
            clone_url("https://github.com", "o/r"),
            "https://github.com/o/r.git"
        );
        // A base with a trailing slash is one URL, not two.
        assert_eq!(
            clone_url("http://mock-git:8000/", "o/r"),
            "http://mock-git:8000/o/r.git"
        );
        assert_eq!(
            clone_url("https://github.com", "git.example.com/o/r"),
            "https://git.example.com/o/r.git"
        );
    }

    #[test]
    fn a_repository_grant_can_name_its_credential() {
        let session = SessionContext {
            session_id: "s".into(),
            owner: "o".into(),
            role: SessionRole::default(),
            grants: vec![
                Grant::new(
                    capability::REPO,
                    serde_json::json!({"repo": "o/app", "access": "rw", "branch": "b"}),
                ),
                Grant::new(
                    capability::REPO,
                    serde_json::json!({"repo": "o/mine", "access": "rw", "branch": "b", "credential": "c1"}),
                ),
            ],
        };
        assert_eq!(session.repo_credential("O/Mine"), Some("c1"));
        assert_eq!(session.repo_credential("o/app"), None);
        assert_eq!(session.repo_credential("o/other"), None);
    }

    #[test]
    fn only_a_grant_that_says_its_credential_is_a_bots_isnt_a_persons() {
        let acting = |fields: Value| {
            let mut params = serde_json::json!({"repo": "git.example.com/o/r", "access": "rw"});
            params
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let session = SessionContext {
                session_id: "s".into(),
                owner: "o".into(),
                role: SessionRole::default(),
                grants: vec![Grant::new(capability::REPO, params)],
            };
            session.repo_as_person("git.example.com/O/R")
        };
        assert!(acting(serde_json::json!({"credential": "c"})));
        assert!(acting(
            serde_json::json!({"credential": "c", "account": "personal"})
        ));
        assert!(acting(
            serde_json::json!({"credential": "c", "account": "Bot"})
        ));
        assert!(!acting(
            serde_json::json!({"credential": "c", "account": "bot"})
        ));
        assert!(!acting(serde_json::json!({})), "the GitHub App");
    }

    #[test]
    fn repository_names_compare_as_github_does() {
        assert!(same_repo("Bo0tzz/Sloppod", "bo0tzz/sloppod"));
        assert_eq!(
            find_repo(&["bo0tzz/sloppod".to_owned()], "BO0TZZ/sloppod").map(String::as_str),
            Some("bo0tzz/sloppod")
        );
        assert_eq!(repo_from_git_path("sloppod.git"), "sloppod");
        assert_eq!(repo_from_git_path("sloppod.git.git"), "sloppod.git");
        assert_eq!(repo_from_git_path("sloppod"), "sloppod");
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;

    #[test]
    fn a_refusal_only_names_tools_the_session_has() {
        assert!(
            SessionRole::Work
                .repo_next_step()
                .contains("request_repository")
        );
        let sub = SessionRole::SubSession { parent: "p".into() }.repo_next_step();
        assert!(
            sub.starts_with("; ")
                && sub.contains("your report")
                && !sub.contains("request_repository")
        );
        assert_eq!(SessionRole::Review.repo_next_step(), "");
        assert!(!SessionRole::Review.acts() && !SessionRole::Utility.acts());
        assert!(SessionRole::Work.acts() && SessionRole::SubSession { parent: "p".into() }.acts());
    }
}

#[cfg(test)]
mod decision_tests {
    use super::*;

    #[test]
    fn a_plugins_refusal_without_expected_is_one_worth_reporting() {
        let plain: Decision =
            serde_json::from_str(r#"{"decision": "deny", "status": 403, "message": "no"}"#)
                .unwrap();
        assert_eq!(plain, Decision::deny("no"));
        assert!(!serde_json::to_string(&plain).unwrap().contains("expected"));
        let expected = serde_json::to_string(&Decision::deny_expected("no")).unwrap();
        assert_eq!(
            serde_json::from_str::<Decision>(&expected).unwrap(),
            Decision::deny_expected("no")
        );
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn a_client_never_keeps_its_own_credentials() {
        let (set, remove) = header_ops(
            vec![("Authorization".into(), "Bearer runtime".into())],
            vec!["X-Extra".into()],
        );
        assert_eq!(
            set,
            [("Authorization".to_owned(), "Bearer runtime".to_owned())]
        );
        // The policy's credential replaces the client's; every other credential header goes.
        assert_eq!(
            remove,
            ["cookie", "proxy-authorization", "x-api-key", "x-extra"]
        );
        let (_, remove) = header_ops(Vec::new(), Vec::new());
        assert_eq!(
            remove,
            [
                "authorization",
                "cookie",
                "proxy-authorization",
                "x-api-key"
            ]
        );
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn a_path_reads_one_way() {
        assert_eq!(path_segments("/v1//keys/").unwrap(), ["v1", "keys"]);
        assert_eq!(path_segments("/v1/%6Beys").unwrap(), ["v1", "keys"]);
        assert_eq!(
            path_segments("/v1/namespaces/a%2Fb").unwrap(),
            ["v1", "namespaces", "a/b"]
        );
        for refused in [
            "/v1/../keys",
            "/v1/%2e%2e/keys",
            "/v1/%2E./keys",
            "/./x",
            "/v1/%ff",
        ] {
            assert!(path_segments(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_workspace_path_is_confined_to_the_workspace() {
        let cwd = "/workspace/repo";
        assert_eq!(
            workspace_path("/workspace/repo/out.png", cwd).unwrap(),
            "repo/out.png"
        );
        assert_eq!(
            workspace_path("docs//shot.png", cwd).unwrap(),
            "repo/docs/shot.png"
        );
        assert_eq!(
            workspace_path("/workspace/tmp/x", "/workspace/work").unwrap(),
            "tmp/x"
        );
        // A file's name isn't a URL: `%2e%2e` is a name like any other, not `..`.
        assert_eq!(workspace_path("%2e%2e/x", cwd).unwrap(), "repo/%2e%2e/x");
        for refused in [
            "../secret",
            "a/../../etc/passwd",
            "./x",
            "/workspace/../etc/passwd",
            "/etc/passwd",
            "/workspacefoo/x",
            "/proc/self/root/etc/passwd",
            "/var/run/secrets/kubernetes.io/serviceaccount/token",
            "/workspace",
            "/workspace/",
            "",
            "a\0b",
        ] {
            assert!(workspace_path(refused, cwd).is_err(), "{refused:?}");
        }
        // The working directory is held to the same rules.
        for cwd in ["/etc", "workspace/repo", "/workspace/repo/.."] {
            assert!(workspace_path("x", cwd).is_err(), "{cwd}");
        }
    }
}
