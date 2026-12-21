//! GitHub App client: installation tokens for the authorizer, and the API calls proposals need.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

pub mod names;

pub const API: &str = "https://api.github.com";

/// Lookups the authorizer makes while deciding a request, which Envoy gives 10 s in all.
const AUTHZ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a repository's installation is trusted: reinstalling the app changes it.
const INSTALLATION_TTL: Duration = Duration::from_secs(600);
/// How long "not installed" is trusted, so reads of public repositories don't ask GitHub every time.
const NOT_INSTALLED_TTL: Duration = Duration::from_secs(60);

/// What a session's read token may have, as far as the installation has them. A fixed list rather than
/// every installation permission at `read`, because some (`workflows`) have no read level.
const READ_PERMISSIONS: &[&str] = &[
    "actions",
    "checks",
    "contents",
    "issues",
    "metadata",
    "pull_requests",
    "statuses",
];

/// When the authorizer let pushes to branches through. A push it admitted may still be landing, so work that needs
/// branches to hold still checks here as well as their heads. The runtime keeps it in Postgres, since any replica's
/// authorizer may admit a push and any replica may carry out a proposal (ADR 38); times are on the log's own clock.
#[async_trait::async_trait]
pub trait PushLog: Send + Sync {
    /// Records that a push to `branch` from the commit `from`, as the client saw the branch, is let through now.
    async fn admit(&self, repo: &str, branch: &str, from: &str) -> anyhow::Result<()>;

    /// Now, on the log's clock: what [`PushLog::pushed_since`] is later asked about.
    async fn mark(&self) -> anyhow::Result<DateTime<Utc>>;

    /// The first of `branches` a push was let through to since `settle` before `since`.
    async fn pushed_since(
        &self,
        repo: &str,
        branches: &[&str],
        since: DateTime<Utc>,
        settle: Duration,
    ) -> anyhow::Result<Option<String>>;

    /// The first of `layers`, each a branch and a commit, that a push from that commit was let through to since
    /// `settle` before `since`. git applies a push only while its branch is still at the commit it was sent from, so
    /// on a branch at that commit these are the only pushes that may still land. One whose commit isn't known counts.
    async fn pushed_from(
        &self,
        repo: &str,
        layers: &[(&str, &str)],
        since: DateTime<Utc>,
        settle: Duration,
    ) -> anyhow::Result<Option<String>>;
}

/// A [`PushLog`] in this process's memory, for tests.
#[cfg(any(test, feature = "test-util"))]
#[derive(Default)]
pub struct LocalPushes {
    admitted: Mutex<HashMap<(String, String), DateTime<Utc>>>,
    /// When a push from each commit was let through, by repository, branch and commit.
    sources: Mutex<HashMap<(String, String, String), DateTime<Utc>>>,
}

#[cfg(any(test, feature = "test-util"))]
#[async_trait::async_trait]
impl PushLog for LocalPushes {
    async fn admit(&self, repo: &str, branch: &str, from: &str) -> anyhow::Result<()> {
        let now = Utc::now();
        self.admitted
            .lock()
            .unwrap()
            .insert((repo.to_lowercase(), branch.to_owned()), now);
        self.sources.lock().unwrap().insert(
            (
                repo.to_lowercase(),
                branch.to_owned(),
                from.to_ascii_lowercase(),
            ),
            now,
        );
        Ok(())
    }

    async fn pushed_from(
        &self,
        repo: &str,
        layers: &[(&str, &str)],
        since: DateTime<Utc>,
        settle: Duration,
    ) -> anyhow::Result<Option<String>> {
        let sources = self.sources.lock().unwrap();
        Ok(layers
            .iter()
            .find(|(branch, sha)| {
                sources
                    .get(&(
                        repo.to_lowercase(),
                        (*branch).to_owned(),
                        sha.to_ascii_lowercase(),
                    ))
                    .is_some_and(|at| *at + settle >= since)
            })
            .map(|(branch, _)| (*branch).to_owned()))
    }

    async fn mark(&self) -> anyhow::Result<DateTime<Utc>> {
        Ok(Utc::now())
    }

    async fn pushed_since(
        &self,
        repo: &str,
        branches: &[&str],
        since: DateTime<Utc>,
        settle: Duration,
    ) -> anyhow::Result<Option<String>> {
        let admitted = self.admitted.lock().unwrap();
        Ok(branches
            .iter()
            .find(|branch| {
                admitted
                    .get(&(repo.to_lowercase(), (**branch).to_owned()))
                    .is_some_and(|at| *at + settle >= since)
            })
            .map(|branch| (*branch).to_owned()))
    }
}

/// Items per page when reading GitHub's lists.
const PAGE: usize = 100;

/// Every item of a paged GitHub list: `fetch` gets page 1, 2, … until one comes back short.
async fn all_pages<F, Fut>(mut fetch: F) -> anyhow::Result<Vec<Value>>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Vec<Value>>>,
{
    let mut all = Vec::new();
    for page in 1.. {
        let items = fetch(page).await?;
        let last = items.len() < PAGE;
        all.extend(items);
        if last {
            break;
        }
    }
    Ok(all)
}

/// How long a stack merged now is waited on to merge, and how often its merge is looked at meanwhile.
const ASYNC_MERGE_WAIT: Duration = Duration::from_secs(120);
const ASYNC_MERGE_POLL: Duration = Duration::from_secs(2);

/// How long a push the authorizer let through may take to land, for work that needs branches to hold still.
const PUSH_SETTLE: Duration = Duration::from_secs(10 * 60);

/// What [`GitHubApp::enable_auto_merge`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoMerge {
    /// Auto-merge is on: it merges once its required checks pass.
    Set,
    /// Its required checks had passed, so it was merged now (or put in its branch's merge queue, for a stack).
    Merged,
}

/// A stack merged at once, but a layer merged at another commit than the one proposed, as this says.
#[derive(Debug)]
pub struct UnreviewedMerge(pub String);

impl std::fmt::Display for UnreviewedMerge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnreviewedMerge {}

/// What [`GitHubApp::enable_auto_merge_held`] sets to merge.
#[derive(Debug, Clone, Copy)]
pub enum MergeTarget<'a> {
    /// A pull request on its own; with `merge_if_clean`, one whose required checks have passed is merged now.
    Pull { merge_if_clean: bool },
    /// A stack's top pull request, for the whole stack, whose pull requests these are, bottom to top.
    Stack(&'a [u64]),
}

/// What [`GitHubApp::enable_auto_merge_held`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Held {
    /// Auto-merge is on.
    Enabled,
    /// Its required checks had passed, so it was merged now, at the head given.
    Merged,
    /// It isn't, for this reason: a push may still be landing or landed meanwhile, so it's for later.
    Unsettled(String),
}

/// What [`GitHubApp::check_merging_stack`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum StackWatch {
    /// Merged, closed, or no longer set to merge: nothing left to watch.
    Done,
    /// Every layer is still at its proposed commit.
    Holding,
    /// This layer moved; the stack's auto-merge is still on, for the watch to turn off.
    Moved(u64),
}

/// A linked stack to merge: its number, its pull requests and each layer's branch and proposed commit, bottom to
/// top, and the top pull request's node id.
#[derive(Clone, Copy)]
pub struct StackMerge<'a> {
    pub stack: u64,
    pub pulls: &'a [u64],
    pub top_node_id: &'a str,
    pub layers: &'a [(&'a str, &'a str)],
}

/// A query string, `?k=v&…`, with every value encoded: a branch name with `#` or `&` in it must not end the value.
fn query(pairs: &[(&str, &str)]) -> String {
    let pairs: Vec<String> = pairs
        .iter()
        .map(|(key, value)| format!("{key}={}", utf8_percent_encode(value, NON_ALPHANUMERIC)))
        .collect();
    format!("?{}", pairs.join("&"))
}

/// A branch as GitHub's pull request filters name it, `owner:branch`.
fn head_ref(repo: &str, branch: &str) -> String {
    let owner = repo.split('/').next().unwrap_or_default();
    format!("{owner}:{branch}")
}

/// A repository, a base commit and a head commit.
type CommitPair = (String, String, String);

/// What [`GitHubApp::conflicts`] found, by repository and the commits of base and head, so a pair that's waiting is
/// worked out once.
static CONFLICTS: LazyLock<Mutex<HashMap<CommitPair, Vec<String>>>> =
    LazyLock::new(Default::default);

/// The files a comparison changes, by path; `None` when GitHub's listing may be cut short (it stops at 300).
fn changed_files(comparison: &Value) -> Option<HashMap<String, Value>> {
    let files = comparison["files"].as_array()?;
    if files.len() >= 300 {
        return None;
    }
    Some(
        files
            .iter()
            .filter_map(|f| Some((f["filename"].as_str()?.to_owned(), f.clone())))
            .collect(),
    )
}

/// A branch name as a URL path segment: its `/`s stay, since GitHub reads them as part of the name there.
fn branch_in_path(branch: &str) -> String {
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'.')
        .remove(b'_');
    utf8_percent_encode(branch, KEEP).to_string()
}

/// One cached token, minted by whichever caller gets the slot first; the others wait for it.
type TokenSlot = Arc<tokio::sync::Mutex<Option<AccessToken>>>;

/// What a token is minted for. `None` is everything the installation has.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TokenScope {
    installation: u64,
    /// Repository names without the owner, lowercase and sorted.
    repositories: Option<Vec<String>>,
    permissions: Option<BTreeMap<String, String>>,
}

impl TokenScope {
    fn full(installation: u64) -> Self {
        TokenScope {
            installation,
            repositories: None,
            permissions: None,
        }
    }

    fn body(&self) -> Value {
        let mut body = json!({});
        if let Some(repositories) = &self.repositories {
            body["repositories"] = json!(repositories);
        }
        if let Some(permissions) = &self.permissions {
            body["permissions"] = json!(permissions);
        }
        body
    }
}

/// A workflow run, or one job of one, by its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunRef {
    Run(u64),
    Job(u64),
}

/// Where a workflow run ran: its head branch, in `repo` (`owner/name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHead {
    pub branch: String,
    pub repo: String,
}

/// Repository names for a token's `repositories`, which are relative to the installation's account.
fn repository_names<'a>(repos: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = repos
        .into_iter()
        .map(|r| r.rsplit('/').next().unwrap_or(r).to_lowercase())
        .collect();
    names.sort();
    names.dedup();
    names
}

fn read_permissions(installation: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    READ_PERMISSIONS
        .iter()
        .filter(|p| installation.contains_key(**p))
        .map(|p| (p.to_string(), "read".to_owned()))
        .collect()
}

/// A push token's permissions: `contents: write`, and `workflows: write` too where the installation has it, so a push
/// may change workflow files. Asking for a permission the installation lacks gets the whole token refused.
fn push_permissions(installation: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut permissions = BTreeMap::from([
        ("contents".to_owned(), "write".to_owned()),
        ("metadata".to_owned(), "read".to_owned()),
    ]);
    if installation
        .get("workflows")
        .is_some_and(|level| level == "write")
    {
        permissions.insert("workflows".to_owned(), "write".to_owned());
    }
    permissions
}

/// The span to run a user-token client's calls in, so each logged call names the session and credential it's for.
/// A credential that's only chosen inside the span (`None`) is recorded there once it is (`record_credential`).
pub fn acting_span(session: &str, credential: Option<&str>) -> tracing::Span {
    let span =
        tracing::info_span!("acting", session = %session, credential = tracing::field::Empty);
    if let Some(credential) = credential {
        span.record("credential", credential);
    }
    span
}

/// Records the credential chosen for the calls that follow in the current `acting_span`.
pub fn record_credential(credential: Option<&str>) {
    tracing::Span::current().record("credential", credential.unwrap_or("app"));
}

/// The GitHub App isn't installed anywhere, so it has no installation token to give.
#[derive(Debug)]
pub struct NoInstallations;

impl std::fmt::Display for NoInstallations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the GitHub App has no installations")
    }
}

impl std::error::Error for NoInstallations {}

/// A GitHub client acting with one identity (ADR 29): the owner's GitHub App, through its installations' tokens, or
/// one of the owner's personal access tokens, used as it is.
pub struct GitHubApp {
    api: String,
    app_id: String,
    /// The App's key; none when acting with a user's token.
    key: Option<EncodingKey>,
    /// The user's token and login, when acting as them instead of the App.
    user: Option<(String, String)>,
    http: reqwest::Client,
    /// Repository (lowercase) to installation, or `None` for not installed, with when it was looked up.
    installations: Mutex<HashMap<String, (Option<u64>, Instant)>>,
    /// What each installation was granted, as `permission: level`.
    permissions: Mutex<HashMap<u64, BTreeMap<String, String>>>,
    tokens: Mutex<HashMap<TokenScope, TokenSlot>>,
    identity: OnceCell<GitIdentity>,
    /// The installation and repository [`GitHubApp::public_read_token`] scopes its tokens to, with when it was chosen.
    public_scope: Mutex<Option<(u64, String, Instant)>>,
}

/// Who commits made with an app's access are by: its bot user; with a user's token, the user.
pub use sloppod_protocol::link::GitIdentity;

#[derive(Deserialize)]
struct AccessToken {
    token: String,
    expires_at: DateTime<Utc>,
}

/// How long a cached token must still last to be handed out again.
const FRESH: std::time::Duration = std::time::Duration::from_secs(5 * 60);

impl AccessToken {
    /// Whether it lasts at least `left` more.
    fn lasts(&self, left: std::time::Duration) -> bool {
        chrono::Duration::from_std(left).is_ok_and(|left| self.expires_at - Utc::now() > left)
    }
}

fn installation_cached(entry: (Option<u64>, Instant), now: Instant) -> Option<Option<u64>> {
    let (id, at) = entry;
    let ttl = if id.is_some() {
        INSTALLATION_TTL
    } else {
        NOT_INSTALLED_TTL
    };
    (now.duration_since(at) < ttl).then_some(id)
}

pub struct Comparison {
    pub diff: String,
    pub commits: Vec<(String, String)>,
    pub ahead_by: u64,
    /// The commit `head` resolved to.
    pub head_sha: String,
}

/// The size of a commit's tree, as [`GitHubApp::tree_size`] counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeSize {
    pub files: u64,
    pub bytes: u64,
    pub truncated: bool,
}

impl GitHubApp {
    pub fn new(app_id: String, private_key_pem: &[u8]) -> anyhow::Result<Self> {
        Self::with_api(API, app_id, private_key_pem)
    }

    /// The App, with GitHub's REST API at `api` rather than [`API`], e.g. a fake one in tests.
    pub fn with_api(api: &str, app_id: String, private_key_pem: &[u8]) -> anyhow::Result<Self> {
        Ok(Self {
            api: api.to_owned(),
            app_id,
            key: Some(
                EncodingKey::from_rsa_pem(private_key_pem)
                    .context("parsing the GitHub App private key")?,
            ),
            user: None,
            http: reqwest::Client::builder()
                .user_agent("sloppod")
                .timeout(Duration::from_secs(60))
                .build()?,
            installations: Mutex::default(),
            permissions: Mutex::default(),
            tokens: Mutex::default(),
            identity: OnceCell::new(),
            public_scope: Mutex::default(),
        })
    }

    /// A client acting as a user, with their fine-grained token: every repository call carries the token as it is.
    pub fn for_user(token: String, login: String) -> anyhow::Result<Self> {
        Self::for_user_with_api(API, token, login)
    }

    pub fn for_user_with_api(api: &str, token: String, login: String) -> anyhow::Result<Self> {
        Ok(Self {
            api: api.to_owned(),
            app_id: String::new(),
            key: None,
            user: Some((token, login)),
            http: reqwest::Client::builder()
                .user_agent("sloppod")
                .timeout(Duration::from_secs(60))
                .build()?,
            installations: Mutex::default(),
            permissions: Mutex::default(),
            tokens: Mutex::default(),
            identity: OnceCell::new(),
            public_scope: Mutex::default(),
        })
    }

    /// Who this client acts as: the user's login, or none for the App.
    pub fn user_login(&self) -> Option<&str> {
        self.user.as_ref().map(|(_, login)| login.as_str())
    }

    /// Logs a call the runtime makes with a user's token (ADR 28's audit). Callers run it inside a span naming the
    /// session and credential it's made for (`acting_span`).
    fn audit(&self, method: &str, path: &str) {
        if let Some(login) = self.user_login() {
            tracing::info!(as_user = login, %method, %path, "runtime call with the owner's GitHub token");
        }
    }

    /// The user's token, when acting as a user: it's used for every repository, whatever the scope asked for.
    fn user_token(&self) -> Option<String> {
        self.user.as_ref().map(|(token, _)| token.clone())
    }

    /// The app's bot user as a git identity, so commits are attributed to it on GitHub; the user, for a user's token.
    /// Either way the email is the account's noreply address, which GitHub attributes by its id.
    pub async fn identity(&self) -> anyhow::Result<GitIdentity> {
        if let Some(token) = self.user_token() {
            return self
                .identity
                .get_or_try_init(|| async {
                    self.audit("GET", "/user");
                    let user: Value = self
                        .http
                        .get(self.url("/user"))
                        .bearer_auth(token)
                        .header("accept", "application/vnd.github+json")
                        .send()
                        .await?
                        .error_for_status()?
                        .json()
                        .await?;
                    let login = user["login"].as_str().context("user without login")?;
                    let id = user["id"].as_u64().context("user without id")?;
                    Ok(GitIdentity {
                        email: format!("{id}+{login}@users.noreply.github.com"),
                        name: login.to_owned(),
                    })
                })
                .await
                .cloned();
        }
        self.identity
            .get_or_try_init(|| async {
                let app: Value = self
                    .app_get("/app")
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let slug = app["slug"].as_str().context("app without slug")?;
                let login = format!("{slug}[bot]");
                let mut request = self
                    .http
                    .get(self.url(&format!("/users/{login}")))
                    .header("accept", "application/vnd.github+json");
                // The bot user is public, so an App installed nowhere is read without a token.
                match self.any_token().await {
                    Ok(token) => request = request.bearer_auth(token),
                    Err(e) if e.is::<NoInstallations>() => {}
                    Err(e) => return Err(e),
                }
                let user: Value = request.send().await?.error_for_status()?.json().await?;
                let id = user["id"].as_u64().context("bot user without id")?;
                Ok(GitIdentity {
                    email: format!("{id}+{login}@users.noreply.github.com"),
                    name: login,
                })
            })
            .await
            .cloned()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn api(&self) -> &str {
        &self.api
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.api)
    }

    fn jwt(&self) -> anyhow::Result<String> {
        let now = Utc::now().timestamp();
        let claims = json!({"iat": now - 60, "exp": now + 540, "iss": self.app_id});
        Ok(jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &claims,
            self.key
                .as_ref()
                .context("acting with a user's token, not as the GitHub App")?,
        )?)
    }

    async fn app_get(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        let response = self
            .http
            .get(self.url(path))
            .bearer_auth(self.jwt()?)
            .header("accept", "application/vnd.github+json")
            .timeout(AUTHZ_TIMEOUT)
            .send()
            .await?;
        Ok(response)
    }

    fn remember_installation(&self, repo: &str, installation: &Value) {
        let id = installation["id"].as_u64();
        if let (Some(id), Some(permissions)) = (id, installation["permissions"].as_object()) {
            let permissions = permissions
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect();
            self.permissions.lock().unwrap().insert(id, permissions);
        }
        self.installations
            .lock()
            .unwrap()
            .insert(repo.to_lowercase(), (id, Instant::now()));
    }

    async fn installation_for(&self, repo: &str) -> anyhow::Result<u64> {
        self.installation(repo)
            .await?
            .with_context(|| format!("the GitHub App is not installed on {repo}"))
    }

    /// Whether the App is installed on `repo`, so it can act there. Always for a user's token, whose reach is checked
    /// against what it listed instead.
    pub async fn installed_on(&self, repo: &str) -> anyhow::Result<bool> {
        if self.user.is_some() {
            return Ok(true);
        }
        Ok(self.installation(repo).await?.is_some())
    }

    /// The App's installation on `repo`, or `None` if it isn't installed there.
    async fn installation(&self, repo: &str) -> anyhow::Result<Option<u64>> {
        let cached = self
            .installations
            .lock()
            .unwrap()
            .get(&repo.to_lowercase())
            .copied();
        let id = match cached.and_then(|entry| installation_cached(entry, Instant::now())) {
            Some(id) => id,
            None => {
                let response = self
                    .http
                    .get(self.url(&format!("/repos/{repo}/installation")))
                    .bearer_auth(self.jwt()?)
                    .header("accept", "application/vnd.github+json")
                    .timeout(AUTHZ_TIMEOUT)
                    .send()
                    .await?;
                let installation = match response.status() {
                    reqwest::StatusCode::NOT_FOUND => Value::Null,
                    status if !status.is_success() => {
                        bail!(
                            "looking up the GitHub App's installation on {repo} failed ({status})"
                        )
                    }
                    _ => response.json::<Value>().await?,
                };
                self.remember_installation(repo, &installation);
                installation["id"].as_u64()
            }
        };
        Ok(id)
    }

    /// What `installation` was granted, or `None` if it's gone.
    async fn installation_permissions(
        &self,
        installation: u64,
    ) -> anyhow::Result<Option<BTreeMap<String, String>>> {
        if let Some(permissions) = self.permissions.lock().unwrap().get(&installation) {
            return Ok(Some(permissions.clone()));
        }
        let response = self
            .app_get(&format!("/app/installations/{installation}"))
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            self.forget_installation(installation);
            return Ok(None);
        }
        let info: Value = response.error_for_status()?.json().await?;
        let permissions: BTreeMap<String, String> = info["permissions"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect();
        self.permissions
            .lock()
            .unwrap()
            .insert(installation, permissions.clone());
        Ok(Some(permissions))
    }

    /// Drops everything cached about an installation that no longer exists, e.g. after the app was reinstalled.
    fn forget_installation(&self, installation: u64) {
        self.installations
            .lock()
            .unwrap()
            .retain(|_, (id, _)| *id != Some(installation));
        self.permissions.lock().unwrap().remove(&installation);
        self.public_scope
            .lock()
            .unwrap()
            .take_if(|(id, _, _)| *id == installation);
        self.tokens
            .lock()
            .unwrap()
            .retain(|scope, _| scope.installation != installation);
    }

    /// A token for `scope`, or `None` if its installation is gone.
    async fn mint(&self, scope: TokenScope) -> anyhow::Result<Option<String>> {
        self.mint_lasting(scope, FRESH).await
    }

    /// A token for `scope` that lasts at least `left` more, or `None` if its installation is gone.
    async fn mint_lasting(
        &self,
        scope: TokenScope,
        left: std::time::Duration,
    ) -> anyhow::Result<Option<String>> {
        let slot = self
            .tokens
            .lock()
            .unwrap()
            .entry(scope.clone())
            .or_default()
            .clone();
        let mut slot = slot.lock().await;
        if let Some(token) = slot.as_ref().filter(|t| t.lasts(left)) {
            return Ok(Some(token.token.clone()));
        }
        let installation = scope.installation;
        let response = self
            .http
            .post(self.url(&format!("/app/installations/{installation}/access_tokens")))
            .bearer_auth(self.jwt()?)
            .header("accept", "application/vnd.github+json")
            .timeout(AUTHZ_TIMEOUT)
            .json(&scope.body())
            .send()
            .await?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND => {
                drop(slot);
                self.forget_installation(installation);
                return Ok(None);
            }
            status if !status.is_success() => {
                let body: Value = response.json().await.unwrap_or(Value::Null);
                bail!(
                    "GitHub refused a token for installation {installation} ({status}): {}",
                    body["message"].as_str().unwrap_or("no message")
                );
            }
            _ => {}
        }
        let token: AccessToken = response.json().await?;
        let value = token.token.clone();
        *slot = Some(token);
        Ok(Some(value))
    }

    /// Mints a token for the scope `scope` works out, or `None` if its installation is gone. A second try works the
    /// scope out afresh, since a gone installation is forgotten.
    async fn mint_scoped<F, Fut>(&self, scope: F) -> anyhow::Result<Option<String>>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<Option<TokenScope>>>,
    {
        self.mint_scoped_lasting(scope, FRESH).await
    }

    /// [`GitHubApp::mint_scoped`], for a token that lasts at least `left` more.
    async fn mint_scoped_lasting<F, Fut>(
        &self,
        scope: F,
        left: std::time::Duration,
    ) -> anyhow::Result<Option<String>>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<Option<TokenScope>>>,
    {
        for _ in 0..2 {
            let Some(scope) = scope().await? else {
                continue;
            };
            if let Some(token) = self.mint_lasting(scope, left).await? {
                return Ok(Some(token));
            }
        }
        Ok(None)
    }

    /// A token with everything the installation on `repo` has. Only for the runtime's own calls, never sessions.
    pub async fn token_for(&self, repo: &str) -> anyhow::Result<String> {
        if let Some(token) = self.user_token() {
            return Ok(token);
        }
        self.mint_scoped(|| async move {
            Ok(Some(TokenScope::full(self.installation_for(repo).await?)))
        })
        .await?
        .with_context(|| format!("the GitHub App's installation on {repo} keeps disappearing"))
    }

    /// A session's read-only token, through the installation on `repo`: it covers the repositories in `granted`
    /// that share that installation (`repo` among them), with [`READ_PERMISSIONS`].
    pub async fn read_token(&self, repo: &str, granted: &[&str]) -> anyhow::Result<String> {
        if let Some(token) = self.user_token() {
            return Ok(token);
        }
        self.mint_scoped(|| async move {
            let installation = self.installation_for(repo).await?;
            let mut covered = vec![repo];
            for other in granted {
                if !sloppod_contracts::same_repo(other, repo)
                    && self.installation_for(other).await.ok() == Some(installation)
                {
                    covered.push(other);
                }
            }
            let Some(permissions) = self.installation_permissions(installation).await? else {
                return Ok(None);
            };
            Ok(Some(TokenScope {
                installation,
                repositories: Some(repository_names(covered)),
                permissions: Some(read_permissions(&permissions)),
            }))
        })
        .await?
        .with_context(|| format!("the GitHub App's installation on {repo} keeps disappearing"))
    }

    /// A read token for public data, for a session with no repository it reads as the App to scope one to: an
    /// installation token for one repository with only `metadata: read`, the narrowest GitHub documents (leaving the
    /// repositories out covers them all). Like any installation token, it reads public data anywhere. The repository
    /// is a public one where the App has one, so the token sees nothing that isn't public; otherwise it also sees that
    /// one private repository's metadata (its name, description, topics and collaborators), never its contents.
    pub async fn public_read_token(&self) -> anyhow::Result<String> {
        self.public_read_token_lasting(FRESH).await
    }

    /// A [`GitHubApp::public_read_token`] that lasts at least `left` more (under the hour GitHub gives a token), for
    /// a holder that keeps it that long.
    pub async fn public_read_token_lasting(
        &self,
        left: std::time::Duration,
    ) -> anyhow::Result<String> {
        if self.user.is_some() {
            bail!("a public read token comes from the GitHub App, not a user's token");
        }
        self.mint_scoped_lasting(
            || async move {
                let (installation, repo) = self.public_scope().await?;
                Ok(Some(TokenScope {
                    installation,
                    repositories: Some(vec![repo]),
                    permissions: Some(BTreeMap::from([("metadata".to_owned(), "read".to_owned())])),
                }))
            },
            left,
        )
        .await?
        .context("the GitHub App's installations keep disappearing")
    }

    /// The installation and repository [`GitHubApp::public_read_token`] is for: the first public repository in the
    /// App's installations, or failing that the first repository.
    async fn public_scope(&self) -> anyhow::Result<(u64, String)> {
        if let Some((id, repo, at)) = self.public_scope.lock().unwrap().clone()
            && at.elapsed() < INSTALLATION_TTL
        {
            return Ok((id, repo));
        }
        let installations = all_pages(|page| async move {
            Ok(self
                .app_get(&format!("/app/installations?per_page={PAGE}&page={page}"))
                .await?
                .error_for_status()?
                .json()
                .await?)
        })
        .await?;
        let mut chosen = None;
        let mut fallback = None;
        // Every page, until a public repository turns up: settling for a private one means its metadata is readable.
        'installations: for id in installations.iter().filter_map(|i| i["id"].as_u64()) {
            let Some(token) = self.mint(TokenScope::full(id)).await? else {
                continue;
            };
            for page in 1.. {
                let listed: Value = self
                    .http
                    .get(self.url(&format!(
                        "/installation/repositories?per_page={PAGE}&page={page}"
                    )))
                    .bearer_auth(&token)
                    .header("accept", "application/vnd.github+json")
                    .timeout(AUTHZ_TIMEOUT)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let repos = listed["repositories"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let name = |r: &Value| Some((id, r["name"].as_str()?.to_lowercase()));
                if let Some(public) = repos
                    .iter()
                    .filter(|r| r["private"] == Value::Bool(false))
                    .find_map(name)
                {
                    chosen = Some(public);
                    break 'installations;
                }
                if fallback.is_none() {
                    fallback = repos.iter().find_map(name);
                }
                if repos.len() < PAGE {
                    break;
                }
            }
        }
        let (id, repo) = chosen
            .or(fallback)
            .context("the GitHub App is installed on no repositories")?;
        *self.public_scope.lock().unwrap() = Some((id, repo.clone(), Instant::now()));
        Ok((id, repo))
    }

    /// A session's token for pushing to `repo`: that repository only, with [`push_permissions`].
    pub async fn push_token(&self, repo: &str) -> anyhow::Result<String> {
        if let Some(token) = self.user_token() {
            return Ok(token);
        }
        self.mint_scoped(|| async move {
            let installation = self.installation_for(repo).await?;
            let Some(permissions) = self.installation_permissions(installation).await? else {
                return Ok(None);
            };
            Ok(Some(TokenScope {
                installation,
                repositories: Some(repository_names([repo])),
                permissions: Some(push_permissions(&permissions)),
            }))
        })
        .await?
        .with_context(|| format!("the GitHub App's installation on {repo} keeps disappearing"))
    }

    /// A session's token for re-running workflow runs' jobs on `repo`: that repository only, with `actions: write`.
    /// `None` when the installation hasn't that permission, since asking for it would get the token refused.
    pub async fn rerun_token(&self, repo: &str) -> anyhow::Result<Option<String>> {
        if let Some(token) = self.user_token() {
            return Ok(Some(token));
        }
        let installation = self.installation_for(repo).await?;
        let writes = self
            .installation_permissions(installation)
            .await?
            .is_some_and(|p| p.get("actions").is_some_and(|level| level == "write"));
        if !writes {
            return Ok(None);
        }
        self.mint_scoped(|| async move {
            Ok(Some(TokenScope {
                installation: self.installation_for(repo).await?,
                repositories: Some(repository_names([repo])),
                permissions: Some(BTreeMap::from([
                    ("actions".to_owned(), "write".to_owned()),
                    ("metadata".to_owned(), "read".to_owned()),
                ])),
            }))
        })
        .await
    }

    /// Where a workflow run of `repo` ran, or the run of one of its jobs: its head branch and the repository that
    /// branch is in (a fork's, for a pull request from one). `None` when there's no such run or job.
    pub async fn run_head(&self, repo: &str, run: RunRef) -> anyhow::Result<Option<RunHead>> {
        let run = match run {
            RunRef::Run(id) => id,
            RunRef::Job(id) => {
                let response = self
                    .repo_get(
                        repo,
                        &format!("/actions/jobs/{id}"),
                        "application/vnd.github+json",
                    )
                    .await?;
                if response.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                let job: Value = response.error_for_status()?.json().await?;
                job["run_id"].as_u64().context("job without run_id")?
            }
        };
        let response = self
            .repo_get(
                repo,
                &format!("/actions/runs/{run}"),
                "application/vnd.github+json",
            )
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let run: Value = response.error_for_status()?.json().await?;
        Ok(Some(RunHead {
            branch: run["head_branch"].as_str().unwrap_or_default().to_owned(),
            repo: run["head_repository"]["full_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        }))
    }

    /// A token from any of the app's installations, for the runtime's reads that aren't tied to one repository. Fails
    /// with [`NoInstallations`] when it has none.
    pub async fn any_token(&self) -> anyhow::Result<String> {
        if let Some(token) = self.user_token() {
            return Ok(token);
        }
        self.mint_scoped(|| async move {
            let cached = self
                .installations
                .lock()
                .unwrap()
                .values()
                .find_map(|(id, _)| *id);
            let installation = match cached {
                Some(id) => id,
                None => {
                    let installations: Vec<Value> = self
                        .app_get("/app/installations")
                        .await?
                        .error_for_status()?
                        .json()
                        .await?;
                    installations.first().ok_or(NoInstallations)?["id"]
                        .as_u64()
                        .context("an installation without an id")?
                }
            };
            Ok(Some(TokenScope::full(installation)))
        })
        .await?
        .context("the GitHub App's installations keep disappearing")
    }

    /// The webhook events the App subscribes to (`GET /app`'s `events`), e.g. `pull_request`. A user's token has no
    /// webhook, so none.
    pub async fn events(&self) -> anyhow::Result<Vec<String>> {
        if self.user.is_some() {
            return Ok(Vec::new());
        }
        let app: Value = self
            .app_get("/app")
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(app["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.as_str().map(str::to_owned))
            .collect())
    }

    /// Repositories the app is installed on.
    pub async fn repos(&self) -> anyhow::Result<Vec<String>> {
        let installations = all_pages(|page| async move {
            Ok(self
                .app_get(&format!("/app/installations?per_page={PAGE}&page={page}"))
                .await?
                .error_for_status()?
                .json()
                .await?)
        })
        .await?;
        let mut repos = Vec::new();
        for installation in installations {
            let Some(id) = installation["id"].as_u64() else {
                continue;
            };
            let Some(token) = self.mint(TokenScope::full(id)).await? else {
                continue;
            };
            let token = &token;
            let accessible = all_pages(|page| async move {
                let listed: Value = self
                    .http
                    .get(self.url(&format!(
                        "/installation/repositories?per_page={PAGE}&page={page}"
                    )))
                    .bearer_auth(token)
                    .header("accept", "application/vnd.github+json")
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok(listed["repositories"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default())
            })
            .await?;
            for repo in &accessible {
                if let Some(name) = repo["full_name"].as_str() {
                    self.remember_installation(name, &installation);
                    repos.push(name.to_owned());
                }
            }
        }
        repos.sort();
        Ok(repos)
    }

    async fn repo_get(
        &self,
        repo: &str,
        path: &str,
        accept: &str,
    ) -> anyhow::Result<reqwest::Response> {
        let token = self.token_for(repo).await?;
        self.audit("GET", &format!("/repos/{repo}{path}"));
        Ok(self
            .http
            .get(self.url(&format!("/repos/{repo}{path}")))
            .bearer_auth(token)
            .header("accept", accept)
            .send()
            .await?)
    }

    pub async fn default_branch(&self, repo: &str) -> anyhow::Result<String> {
        let info: Value = self
            .repo_get(repo, "", "application/vnd.github+json")
            .await?
            .error_for_status()?
            .json()
            .await?;
        info["default_branch"]
            .as_str()
            .map(str::to_owned)
            .context("repository without default branch")
    }

    /// A file as it is at the head of the repository's default branch, which changes only through reviewed pull
    /// requests (ADR 36): the branch, the commit it was read at, and the file's content, none if it isn't there.
    pub async fn default_branch_file(
        &self,
        repo: &str,
        path: &str,
    ) -> anyhow::Result<(String, String, Option<Vec<u8>>)> {
        let branch = self.default_branch(repo).await?;
        let commit = self
            .commit_of(repo, &branch)
            .await?
            .context("the default branch has no commit")?;
        let response = self
            .repo_get(
                repo,
                &format!("/contents/{}?ref={commit}", branch_in_path(path)),
                "application/vnd.github.raw+json",
            )
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok((branch, commit, None));
        }
        let content = response.error_for_status()?.bytes().await?.to_vec();
        Ok((branch, commit, Some(content)))
    }

    pub async fn compare(&self, repo: &str, base: &str, head: &str) -> anyhow::Result<Comparison> {
        self.compare_if_found(repo, base, head)
            .await?
            .ok_or_else(|| anyhow::anyhow!("branch {head} not found on {repo}; push it first"))
    }

    /// Compares `head` with `base`; `None` when either isn't on GitHub, e.g. a branch that was never pushed.
    pub async fn compare_if_found(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Comparison>> {
        let range = format!(
            "/compare/{}...{}",
            branch_in_path(base),
            branch_in_path(head)
        );
        let response = self
            .repo_get(repo, &range, "application/vnd.github+json")
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let info: Value = response.error_for_status()?.json().await?;
        let head_sha = self.branch_sha(repo, head).await?;
        let commits = info["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                (
                    c["sha"].as_str().unwrap_or_default().to_owned(),
                    c["commit"]["message"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        let diff = self
            .repo_get(repo, &range, "application/vnd.github.diff")
            .await?
            .error_for_status()?
            .text()
            .await?;
        Ok(Some(Comparison {
            diff,
            commits,
            ahead_by: info["ahead_by"].as_u64().unwrap_or(0),
            head_sha,
        }))
    }

    /// Whether `commit` is `ancestor` or has it in its history; `None` when either isn't on GitHub.
    pub async fn descends_from(
        &self,
        repo: &str,
        ancestor: &str,
        commit: &str,
    ) -> anyhow::Result<Option<bool>> {
        let token = self.token_for(repo).await?;
        self.descends_from_with(&token, repo, ancestor, commit)
            .await
    }

    /// [`GitHubApp::descends_from`] on a public repository the App needn't be installed on, such as the one sloppod is
    /// built from: read with the App's [`GitHubApp::public_read_token`].
    pub async fn descends_from_public(
        &self,
        repo: &str,
        ancestor: &str,
        commit: &str,
    ) -> anyhow::Result<Option<bool>> {
        let token = self.public_read_token().await?;
        self.descends_from_with(&token, repo, ancestor, commit)
            .await
    }

    async fn descends_from_with(
        &self,
        token: &str,
        repo: &str,
        ancestor: &str,
        commit: &str,
    ) -> anyhow::Result<Option<bool>> {
        let path = format!(
            "/repos/{repo}/compare/{}...{}",
            branch_in_path(ancestor),
            branch_in_path(commit)
        );
        self.audit("GET", &path);
        let response = self
            .http
            .get(self.url(&path))
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json")
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let info: Value = response.error_for_status()?.json().await?;
        Ok(Some(matches!(
            info["status"].as_str(),
            Some("ahead" | "identical")
        )))
    }

    /// The files `head` changes against `base` (both sides of a rename), from the one comparison call
    /// [`GitHubApp::compare_if_found`] starts with; `None` when either isn't on GitHub. GitHub lists at most 300.
    pub async fn changed_paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Vec<String>>> {
        let range = format!(
            "/compare/{}...{}",
            branch_in_path(base),
            branch_in_path(head)
        );
        let response = self
            .repo_get(repo, &range, "application/vnd.github+json")
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let info: Value = response.error_for_status()?.json().await?;
        let mut paths: Vec<String> = info["files"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|f| [&f["filename"], &f["previous_filename"]])
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect();
        paths.sort_unstable();
        paths.dedup();
        Ok(Some(paths))
    }

    /// The commit a branch (or commit) points to.
    pub async fn branch_sha(&self, repo: &str, reference: &str) -> anyhow::Result<String> {
        let commit: Value = self
            .repo_json(repo, &format!("/commits/{}", branch_in_path(reference)))
            .await?;
        commit["sha"]
            .as_str()
            .map(str::to_owned)
            .context("commit without sha")
    }

    /// A token that reads `repo`'s contents for the runtime (#403's skills): its installation's when the App is on it,
    /// else one for public data, or none when the App can't mint that either and the read goes unauthenticated.
    async fn reading_token(&self, repo: &str) -> anyhow::Result<Option<String>> {
        if let Some(token) = self.user_token() {
            return Ok(Some(token));
        }
        if self.installation(repo).await?.is_some() {
            return self.token_for(repo).await.map(Some);
        }
        Ok(self.public_read_token().await.ok())
    }

    /// The commit `reference` (a branch, tag or commit) names in `repo`, or `None` when there's no such repository or
    /// reference that the runtime can read.
    pub async fn commit_of(&self, repo: &str, reference: &str) -> anyhow::Result<Option<String>> {
        let mut request = self
            .http
            .get(self.url(&format!(
                "/repos/{repo}/commits/{}",
                branch_in_path(reference)
            )))
            .header("accept", "application/vnd.github.sha");
        if let Some(token) = self.reading_token(repo).await? {
            request = request.bearer_auth(token);
        }
        self.audit("GET", &format!("/repos/{repo}/commits"));
        let response = request.send().await?;
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return Ok(None);
        }
        let sha = response.error_for_status()?.text().await?.trim().to_owned();
        anyhow::ensure!(
            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "GitHub answered with something that isn't a commit"
        );
        Ok(Some(sha.to_ascii_lowercase()))
    }

    /// `repo`'s tree at commit `sha`, as the gzipped tarball GitHub makes of it, refused when it's over `limit` bytes.
    pub async fn tarball(&self, repo: &str, sha: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
        use futures::StreamExt;

        let mut request = self
            .http
            .get(self.url(&format!("/repos/{repo}/tarball/{sha}")));
        if let Some(token) = self.reading_token(repo).await? {
            request = request.bearer_auth(token);
        }
        self.audit("GET", &format!("/repos/{repo}/tarball"));
        let response = request.send().await?.error_for_status()?;
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk?);
            anyhow::ensure!(
                body.len() <= limit,
                "{repo} is over {} MiB as an archive",
                limit >> 20
            );
        }
        Ok(body)
    }

    /// Whether `branch` is on GitHub: a merged pull request's head is gone once GitHub deletes it.
    pub async fn branch_exists(&self, repo: &str, branch: &str) -> anyhow::Result<bool> {
        let response = self
            .repo_get(
                repo,
                &format!("/branches/{}", branch_in_path(branch)),
                "application/vnd.github+json",
            )
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        response.error_for_status()?;
        Ok(true)
    }

    /// The pull request from `branch` that merged last, if one did, as GitHub's REST API has it.
    pub async fn merged_pull_from(
        &self,
        repo: &str,
        branch: &str,
    ) -> anyhow::Result<Option<Value>> {
        let pulls: Vec<Value> = self
            .repo_json(
                repo,
                &format!(
                    "/pulls{}",
                    query(&[
                        ("state", "closed"),
                        ("head", &head_ref(repo, branch)),
                        ("sort", "updated"),
                        ("direction", "desc"),
                    ])
                ),
            )
            .await?;
        Ok(pulls.into_iter().find(|p| p["merged_at"].is_string()))
    }

    /// Whether the commit `sha` is in `reference`'s history.
    pub async fn contains(&self, repo: &str, reference: &str, sha: &str) -> anyhow::Result<bool> {
        let info: Value = self
            .repo_json(
                repo,
                &format!("/compare/{sha}...{}", branch_in_path(reference)),
            )
            .await?;
        Ok(matches!(
            info["status"].as_str(),
            Some("ahead" | "identical")
        ))
    }

    /// Merges `from` into the branch `into` with a merge commit, as `git merge` would: the commit `into` is at
    /// afterwards, or `None` when they conflict.
    pub async fn merge_into(
        &self,
        repo: &str,
        into: &str,
        from: &str,
        message: &str,
    ) -> anyhow::Result<Option<String>> {
        let token = self.token_for(repo).await?;
        self.audit("POST", &format!("/repos/{repo}/merges"));
        let response = self
            .http
            .post(self.url(&format!("/repos/{repo}/merges")))
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json")
            .json(&json!({"base": into, "head": from, "commit_message": message}))
            .send()
            .await?;
        match response.status() {
            reqwest::StatusCode::CONFLICT => Ok(None),
            // Nothing to merge: `into` has it all already.
            reqwest::StatusCode::NO_CONTENT => Ok(Some(self.branch_sha(repo, into).await?)),
            status if status.is_success() => {
                let body: Value = response.json().await?;
                Ok(body["sha"].as_str().map(str::to_owned))
            }
            status => {
                let body: Value = response.json().await.unwrap_or(Value::Null);
                bail!(
                    "GitHub refused it ({status}): {}",
                    body["message"].as_str().unwrap_or("no message")
                )
            }
        }
    }

    /// The files that conflict when `base` is merged into the commit `head`, as `git merge` would find them, without
    /// writing anything: GitHub merges only into a branch. A file changed on one side only can't conflict; one
    /// changed on both is merged three ways here. Empty when it merges cleanly, and when that can't be told for sure
    /// (a rename, or more files than GitHub lists), so a change that merges is never called conflicting.
    pub async fn conflicts(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Vec<String>> {
        let base_sha = self.branch_sha(repo, base).await?;
        let key = (repo.to_owned(), base_sha.clone(), head.to_owned());
        if let Some(known) = CONFLICTS.lock().unwrap().get(&key) {
            return Ok(known.clone());
        }
        let found = self.find_conflicts(repo, &base_sha, head).await?;
        let mut known = CONFLICTS.lock().unwrap();
        if known.len() >= 1000 {
            known.clear();
        }
        known.insert(key, found.clone());
        Ok(found)
    }

    async fn find_conflicts(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Vec<String>> {
        let theirs: Value = self
            .repo_json(repo, &format!("/compare/{base}...{head}"))
            .await?;
        // Ahead, behind or identical: one side has all of the other.
        if theirs["status"] != "diverged" {
            return Ok(Vec::new());
        }
        let ancestor = theirs["merge_base_commit"]["sha"]
            .as_str()
            .context("comparison without merge base")?;
        let ours: Value = self
            .repo_json(repo, &format!("/compare/{ancestor}...{base}"))
            .await?;
        let (Some(ours), Some(theirs)) = (changed_files(&ours), changed_files(&theirs)) else {
            return Ok(Vec::new());
        };
        let mut conflicts = Vec::new();
        for (path, mine) in &ours {
            let Some(other) = theirs.get(path) else {
                continue;
            };
            let status = |f: &Value| f["status"].as_str().unwrap_or_default().to_owned();
            let (mine_status, other_status) = (status(mine), status(other));
            let moved = |s: &str| s == "renamed" || s == "copied";
            if mine["sha"] == other["sha"] || moved(&mine_status) || moved(&other_status) {
                continue;
            }
            let conflicting = match (mine_status.as_str(), other_status.as_str()) {
                ("removed", "removed") => false,
                // Changed on one side and deleted on the other.
                ("removed", _) | (_, "removed") => true,
                (mine_status, other_status) => {
                    let original = if mine_status == "added" || other_status == "added" {
                        Vec::new()
                    } else {
                        self.file_at(repo, path, ancestor).await?
                    };
                    let blob = |f: &Value| f["sha"].as_str().unwrap_or_default().to_owned();
                    let mine = self.blob(repo, &blob(mine)).await?;
                    let other = self.blob(repo, &blob(other)).await?;
                    // Content changed on one side only, say with the other changing its mode alone, takes that side.
                    let both = mine != original && other != original && mine != other;
                    // Binary, which git doesn't merge: changed both ways, it conflicts.
                    both && ([&original, &mine, &other].iter().any(|b| b.contains(&0))
                        || diffy::merge_bytes(&original, &mine, &other).is_err())
                }
            };
            if conflicting {
                conflicts.push(path.clone());
            }
        }
        conflicts.sort();
        Ok(conflicts)
    }

    async fn blob(&self, repo: &str, sha: &str) -> anyhow::Result<Vec<u8>> {
        self.raw(repo, &format!("/git/blobs/{sha}")).await
    }

    async fn file_at(&self, repo: &str, path: &str, sha: &str) -> anyhow::Result<Vec<u8>> {
        self.raw(
            repo,
            &format!("/contents/{}?ref={sha}", branch_in_path(path)),
        )
        .await
    }

    async fn raw(&self, repo: &str, path: &str) -> anyhow::Result<Vec<u8>> {
        Ok(self
            .repo_get(repo, path, "application/vnd.github.raw+json")
            .await?
            .error_for_status()?
            .bytes()
            .await?
            .to_vec())
    }

    /// How many files the tree at commit `sha` has and their size in bytes, and whether GitHub's listing was cut
    /// short (it stops at 100,000 entries or 7 MB), in which case there are more.
    pub async fn tree_size(&self, repo: &str, sha: &str) -> anyhow::Result<TreeSize> {
        let tree: Value = self
            .repo_json(repo, &format!("/git/trees/{sha}?recursive=1"))
            .await?;
        let blobs = tree["tree"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["type"] == "blob");
        let (files, bytes) = blobs.fold((0, 0), |(files, bytes), entry| {
            (files + 1, bytes + entry["size"].as_u64().unwrap_or(0))
        });
        Ok(TreeSize {
            files,
            bytes,
            truncated: tree["truncated"].as_bool() == Some(true),
        })
    }

    /// Turns auto-merge off on open pull requests from `branch`, returning their numbers.
    pub async fn disable_auto_merge(&self, repo: &str, branch: &str) -> anyhow::Result<Vec<u64>> {
        let headed: Vec<Value> = self
            .repo_json(
                repo,
                &format!(
                    "/pulls{}",
                    query(&[("state", "open"), ("head", &head_ref(repo, branch))])
                ),
            )
            .await?;
        // A stack merges through auto-merge on its top pull request covering the layers below, so a push to any layer
        // turns that off too, for the whole stack.
        let mut numbers: Vec<(u64, bool)> = Vec::new();
        for pull in headed.iter().filter_map(|p| p["number"].as_u64()) {
            match self.stack_of(repo, pull).await? {
                Some(stack) => numbers.extend(
                    self.stack_members(repo, stack)
                        .await?
                        .into_iter()
                        .map(|n| (n, true)),
                ),
                None => numbers.push((pull, false)),
            }
        }
        numbers.sort_unstable();
        numbers.dedup();
        let mut disabled = Vec::new();
        for (number, stacked) in numbers {
            let pull: Value = self.repo_json(repo, &format!("/pulls/{number}")).await?;
            if pull["state"] != "open" || pull["auto_merge"].is_null() {
                continue;
            }
            self.disable_pull_auto_merge_in(
                repo,
                pull["node_id"].as_str().unwrap_or_default(),
                stacked,
            )
            .await?;
            disabled.push(number);
        }
        Ok(disabled)
    }

    /// Turns auto-merge off on the pull request `node_id`; with `include_stack`, the stack's auto-merge covering it,
    /// for every layer it covers, as a stacked pull request's is.
    pub async fn disable_pull_auto_merge_in(
        &self,
        repo: &str,
        node_id: &str,
        include_stack: bool,
    ) -> anyhow::Result<()> {
        let mutation = if include_stack {
            "mutation($id: ID!) { disablePullRequestAutoMerge(input: {pullRequestId: $id, includeStack: true}) { \
             clientMutationId } }"
        } else {
            "mutation($id: ID!) { disablePullRequestAutoMerge(input: {pullRequestId: $id}) { clientMutationId } }"
        };
        self.graphql(repo, mutation, json!({"id": node_id}))
            .await
            .map(|_| ())
    }

    /// Runs a GraphQL query or mutation with the repository's token; GraphQL errors come back as errors.
    pub async fn graphql(
        &self,
        repo: &str,
        query: &str,
        variables: Value,
    ) -> anyhow::Result<Value> {
        let token = self.token_for(repo).await?;
        self.audit("POST", &format!("/graphql ({repo})"));
        let response: Value = self
            .http
            .post(self.url("/graphql"))
            .bearer_auth(token)
            .json(&json!({"query": query, "variables": variables}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(error) = response["errors"].as_array().and_then(|e| e.first()) {
            bail!("{}", error["message"].as_str().unwrap_or("unknown error"));
        }
        Ok(response)
    }

    /// A GET of the repository's REST API, as JSON.
    async fn repo_json<T: serde::de::DeserializeOwned>(
        &self,
        repo: &str,
        path: &str,
    ) -> anyhow::Result<T> {
        Ok(self
            .repo_get(repo, path, "application/vnd.github+json")
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn repo_post(&self, repo: &str, path: &str, payload: &Value) -> anyhow::Result<Value> {
        self.repo_send(reqwest::Method::POST, repo, path, Some(payload))
            .await
    }

    /// A write to the repository's REST API with its installation's token; GitHub's refusal comes back as an error.
    async fn repo_send(
        &self,
        method: reqwest::Method,
        repo: &str,
        path: &str,
        payload: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let (status, body) = self.repo_exchange(method, repo, path, payload).await?;
        if !status.is_success() {
            bail!(
                "GitHub refused it ({status}): {}",
                body["message"].as_str().unwrap_or("no message")
            );
        }
        Ok(body)
    }

    /// A write to the repository's REST API with its installation's token, with the status GitHub answered.
    async fn repo_exchange(
        &self,
        method: reqwest::Method,
        repo: &str,
        path: &str,
        payload: Option<&Value>,
    ) -> anyhow::Result<(reqwest::StatusCode, Value)> {
        let token = self.token_for(repo).await?;
        self.audit(method.as_str(), &format!("/repos/{repo}{path}"));
        let mut request = self
            .http
            .request(method, self.url(&format!("/repos/{repo}{path}")))
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json");
        if let Some(payload) = payload {
            request = request.json(&without_agent_credits_in(payload));
        }
        let response = request.send().await?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        Ok((status, body))
    }

    pub async fn create_pull(&self, repo: &str, payload: &Value) -> anyhow::Result<Value> {
        let body = self.repo_post(repo, "/pulls", payload).await?;
        Ok(json!({"url": body["html_url"], "number": body["number"], "node_id": body["node_id"]}))
    }

    /// Has GitHub merge a pull request once its required checks pass, with a merge method the repository allows.
    /// GitHub won't set auto-merge on one that can merge already ("Pull request is in clean status"): with
    /// `merge_if_clean`, that one is merged now instead, at the same head and with the same message, as auto-merge would
    /// have. A stack's top goes through [`Self::enable_stack_auto_merge`] instead: GitHub refuses this on a stacked pull
    /// request.
    pub async fn enable_auto_merge(
        &self,
        repo: &str,
        pull_node_id: &str,
        expected_head: &str,
        merge_if_clean: bool,
    ) -> anyhow::Result<AutoMerge> {
        let (info, method) = self.merge_method(repo).await?;
        let pull_info = || async {
            let pull = self
                .graphql(
                    repo,
                    "query($id: ID!) { node(id: $id) { ... on PullRequest { number title body } } }",
                    json!({"id": pull_node_id}),
                )
                .await?;
            anyhow::Ok(pull["data"]["node"].clone())
        };
        // GitHub's own message for a squash lists every commit's author as a co-author, the bot among them, so the
        // message is given: the pull request's title and description, as a person merging by hand would see them. A
        // rebase keeps the commits' own messages.
        let (pull, message) = if method == "REBASE" {
            (None, None)
        } else {
            let pull = pull_info().await?;
            let message = merge_message(&pull);
            (Some(pull), Some(message))
        };
        let enabled = self
            .arm_auto_merge(
                repo,
                pull_node_id,
                method,
                expected_head,
                message.as_ref(),
                false,
            )
            .await;
        match enabled {
            Ok(_) => Ok(AutoMerge::Set),
            Err(e) if merge_if_clean && e.to_string().contains("clean status") => {
                let pull = match pull {
                    Some(pull) => pull,
                    None => pull_info().await?,
                };
                let number = pull["number"]
                    .as_u64()
                    .context("GitHub didn't say the pull request's number")?;
                // The merge API pins the head (`sha`), as auto-merge does, so a push that landed meanwhile fails it; but
                // not the base, so that is read again just before. Every caller sets to merge only pull requests onto
                // the default branch. A retarget between this read and the merge isn't caught.
                let now = self.pull(repo, number).await?;
                let default = info["default_branch"].as_str().unwrap_or_default();
                if now["base"]["ref"].as_str() != Some(default) {
                    bail!(
                        "#{number} is onto `{}` now, not `{default}`, so it wasn't merged",
                        now["base"]["ref"].as_str().unwrap_or_default()
                    );
                }
                let mut payload =
                    json!({"sha": expected_head, "merge_method": method.to_lowercase()});
                if let Some((headline, body)) = message {
                    payload["commit_title"] = json!(headline);
                    payload["commit_message"] = json!(body);
                }
                self.repo_send(
                    reqwest::Method::PUT,
                    repo,
                    &format!("/pulls/{number}/merge"),
                    Some(&payload),
                )
                .await?;
                Ok(AutoMerge::Merged)
            }
            Err(e) => Err(e),
        }
    }

    /// The repository's settings, and the merge method auto-merge uses: the first it allows of squash, merge and
    /// rebase.
    async fn merge_method(&self, repo: &str) -> anyhow::Result<(Value, &'static str)> {
        let info: Value = self
            .repo_get(repo, "", "application/vnd.github+json")
            .await?
            .error_for_status()?
            .json()
            .await?;
        let method = [
            ("allow_squash_merge", "SQUASH"),
            ("allow_merge_commit", "MERGE"),
            ("allow_rebase_merge", "REBASE"),
        ]
        .into_iter()
        .find(|(setting, _)| info[*setting].as_bool() == Some(true))
        .map(|(_, method)| method)
        .context("the repository allows no merge method")?;
        Ok((info, method))
    }

    /// GitHub's `enablePullRequestAutoMerge` at `head`, with the commit message given if any; with `include_stack`, for
    /// the pull request and every one below it in its stack.
    async fn arm_auto_merge(
        &self,
        repo: &str,
        node_id: &str,
        method: &str,
        head: &str,
        message: Option<&(String, String)>,
        include_stack: bool,
    ) -> anyhow::Result<Value> {
        let mut variables = json!({"id": node_id, "method": method, "head": head});
        let (declared, given) = match message {
            None => ("", ""),
            Some((headline, body)) => {
                variables["headline"] = json!(headline);
                variables["body"] = json!(body);
                (
                    ", $headline: String!, $body: String!",
                    ", commitHeadline: $headline, commitBody: $body",
                )
            }
        };
        let stack = if include_stack {
            ", includeStack: true"
        } else {
            ""
        };
        let mutation = format!(
            "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!{declared}) {{ \
             enablePullRequestAutoMerge(input: {{pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $head\
             {stack}{given}}}) {{ clientMutationId }} }}"
        );
        self.graphql(repo, &mutation, variables).await
    }

    /// Has a stack merge itself once its required checks pass: auto-merge on its top pull request `node_id`, covering
    /// every layer below it (`includeStack`; GitHub refuses auto-merge on a stacked pull request alone), with the top
    /// pinned at the last of `layers`. `pulls` are the stack's, bottom to top, as `layers` are its branches and the
    /// commits they were proposed at. No commit message is given: it would be the top's, on every layer's commit, so
    /// GitHub's own is kept for each.
    ///
    /// GitHub won't set it on a stack whose every layer can merge already ("not needed"): that one is merged now
    /// instead, through the asynchronous merge (the only one that merges a stack), with the top pinned at its commit
    /// as auto-merge would; the layers below aren't pinned, so once it has merged each one's merged head is checked
    /// against the commit it was proposed at.
    pub async fn enable_stack_auto_merge(
        &self,
        repo: &str,
        node_id: &str,
        pulls: &[u64],
        layers: &[(&str, &str)],
    ) -> anyhow::Result<AutoMerge> {
        let (Some(&top), Some(&bottom), Some((_, top_sha))) =
            (pulls.last(), pulls.first(), layers.last())
        else {
            bail!("the stack has no layers");
        };
        if pulls.len() != layers.len() {
            bail!(
                "the stack has {} pull requests but {} layers",
                pulls.len(),
                layers.len()
            );
        }
        let (info, method) = self.merge_method(repo).await?;
        let refused = match self
            .arm_auto_merge(repo, node_id, method, top_sha, None, true)
            .await
        {
            Ok(_) => return Ok(AutoMerge::Set),
            Err(e) if e.to_string().contains("not needed") => e,
            Err(e) => return Err(e),
        };
        tracing::info!(%repo, top, reason = %refused, "merging a stack now that every layer can merge");
        // As with a single pull request merged now: the bottom's base is read just before, since nothing pins it.
        let default = info["default_branch"].as_str().unwrap_or_default();
        let base = self.pull(repo, bottom).await?["base"]["ref"].clone();
        if base.as_str() != Some(default) {
            bail!(
                "#{bottom} is onto `{}` now, not `{default}`, so the stack wasn't merged",
                base.as_str().unwrap_or_default()
            );
        }
        let path = format!("/pulls/{top}/merge-async");
        let payload = json!({"sha": top_sha, "merge_method": method.to_lowercase()});
        let (status, mut result) = self
            .repo_exchange(reqwest::Method::PUT, repo, &path, Some(&payload))
            .await?;
        match status.as_u16() {
            200 | 202 => {}
            // One asked for already, by an earlier attempt: it's ours if it's pinned to the same head.
            409 if result["details"]["expected_head_sha"].as_str() == Some(*top_sha) => {}
            _ => bail!(
                "GitHub refused to merge the stack ({status}): {}",
                result["details"]["message"]
                    .as_str()
                    .or(result["message"].as_str())
                    .unwrap_or("no message")
            ),
        }
        let deadline = Instant::now() + ASYNC_MERGE_WAIT;
        while result["status"] == "pending" {
            if Instant::now() >= deadline {
                bail!(
                    "GitHub was still merging the stack after {}s: check whether #{top} merged",
                    ASYNC_MERGE_WAIT.as_secs()
                );
            }
            let uuid = result["details"]["uuid"]
                .as_str()
                .context("GitHub didn't say which merge request it is")?
                .to_owned();
            tokio::time::sleep(ASYNC_MERGE_POLL).await;
            result = self.repo_json(repo, &format!("{path}/{uuid}")).await?;
        }
        match result["status"].as_str() {
            Some("merged") => {}
            // Queued to merge, pinned as a merge now is: the queue merges what it was given.
            Some("enqueued") => return Ok(AutoMerge::Merged),
            _ => bail!(
                "GitHub couldn't merge the stack: {}",
                result["details"]["message"]
                    .as_str()
                    .unwrap_or("no reason given")
            ),
        }
        for (number, (_, sha)) in pulls.iter().zip(layers) {
            let pull = self.pull(repo, *number).await?;
            let merged = pull["head"]["sha"].as_str().unwrap_or_default();
            if merged != *sha {
                return Err(UnreviewedMerge(format!(
                    "#{number} merged at {merged}, not at {sha}, the commit it was proposed at: what merged wasn't \
                     all reviewed"
                ))
                .into());
            }
        }
        Ok(AutoMerge::Merged)
    }

    /// An open pull request from `head` into `base`, if there is one, in `create_pull`'s result shape.
    pub async fn open_pull(
        &self,
        repo: &str,
        head: &str,
        base: &str,
    ) -> anyhow::Result<Option<Value>> {
        let pulls: Vec<Value> = self
            .repo_json(
                repo,
                &format!(
                    "/pulls{}",
                    query(&[
                        ("state", "open"),
                        ("head", &head_ref(repo, head)),
                        ("base", base)
                    ])
                ),
            )
            .await?;
        Ok(pulls.first().map(|body| {
            json!({"url": body["html_url"], "number": body["number"], "node_id": body["node_id"]})
        }))
    }

    /// The base branch of the open pull request from `branch` of `repo`: `pull`'s if it's still open from there,
    /// otherwise the first open one's from it, if any.
    pub async fn open_pull_base(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> anyhow::Result<Option<String>> {
        if let Some(number) = pull {
            let pull = self.pull(repo, number).await?;
            let head = &pull["head"];
            if pull["state"] == "open"
                && head["ref"] == branch
                && head["repo"]["full_name"]
                    .as_str()
                    .is_some_and(|r| sloppod_contracts::same_repo(r, repo))
            {
                return Ok(pull["base"]["ref"].as_str().map(str::to_owned));
            }
        }
        let pulls: Vec<Value> = self
            .repo_json(
                repo,
                &format!(
                    "/pulls{}",
                    query(&[("state", "open"), ("head", &head_ref(repo, branch))])
                ),
            )
            .await?;
        Ok(pulls
            .first()
            .and_then(|p| p["base"]["ref"].as_str())
            .map(str::to_owned))
    }

    /// The number of the stack a pull request is in, if any (GitHub's stacked pull requests).
    /// None too when the repository doesn't have stacked pull requests, which GitHub answers with a 404.
    pub async fn stack_of(&self, repo: &str, pull: u64) -> anyhow::Result<Option<u64>> {
        let response = self
            .repo_get(
                repo,
                &format!("/stacks?pull_request={pull}"),
                "application/vnd.github+json",
            )
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let stacks: Vec<Value> = response.error_for_status()?.json().await?;
        Ok(stacks.first().and_then(|stack| stack["number"].as_u64()))
    }

    /// Has a stack merge itself once its required checks pass, through auto-merge on its top pull request covering the
    /// whole stack ([`Self::enable_stack_auto_merge`]), at `top_sha`; one whose every layer can merge already is merged
    /// now ([`AutoMerge::Merged`]). Refused unless the stack holds exactly `pulls`, bottom to top: others in it would
    /// merge unreviewed.
    ///
    /// `layers` are each layer's branch and the commit it was proposed at, bottom to top. After turning auto-merge
    /// on, every layer must still be there with no push let through to it since `since`, or it's turned off again:
    /// the push guard only turns off auto-merge that's already on, and a push it let through earlier may land late.
    pub async fn auto_merge_stack(
        &self,
        repo: &str,
        merge: &StackMerge<'_>,
        pushes: &dyn PushLog,
        since: DateTime<Utc>,
    ) -> anyhow::Result<AutoMerge> {
        let StackMerge {
            stack,
            pulls,
            top_node_id,
            layers,
        } = *merge;
        let members = self.stack_members(repo, stack).await?;
        if members != pulls {
            bail!("stack #{stack} holds other pull requests than these");
        }
        let Some((_, top_sha)) = layers.last() else {
            bail!("the stack has no layers");
        };
        match self
            .enable_auto_merge_held(
                repo,
                top_node_id,
                layers,
                top_sha,
                pushes,
                since,
                MergeTarget::Stack(pulls),
            )
            .await?
        {
            Held::Enabled => Ok(AutoMerge::Set),
            Held::Merged => Ok(AutoMerge::Merged),
            Held::Unsettled(why) => bail!("{why}"),
        }
    }

    /// Turns auto-merge on for the pull request `node_id` at `sha`, only while each of `branches` is at the commit
    /// given and no push was let through to it since `since`. The push guard only turns off auto-merge that's already
    /// on, so a push it let through lately may still land on a head unchecked: one sent from a branch's given commit
    /// within the last few minutes keeps it off (one sent from another commit can't land while the branch is at the
    /// given one), and one let through or landed while it went on turns it off again. GitHub can't merge
    /// commits before their required checks pass, so turning it off in time is enough. Any doubt turns it off.
    /// With [`MergeTarget::Pull`]'s `merge_if_clean`, one whose required checks have already passed is merged now instead
    /// ([`Held::Merged`]), as a stack's top always is ([`MergeTarget::Stack`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn enable_auto_merge_held(
        &self,
        repo: &str,
        node_id: &str,
        branches: &[(&str, &str)],
        sha: &str,
        pushes: &dyn PushLog,
        since: DateTime<Utc>,
        target: MergeTarget<'_>,
    ) -> anyhow::Result<Held> {
        let names: Vec<&str> = branches.iter().map(|(branch, _)| *branch).collect();
        // The authorizer sees a push start, not land, so a push it let through lately may still be on its way. Only one
        // sent from the commit a branch is to be at can land on it there; any other fails git's check of the branch's
        // old commit, as long as the branch is still at the commit given, which is checked next.
        if let Some(branch) = pushes
            .pushed_from(repo, branches, since, PUSH_SETTLE)
            .await?
        {
            return Ok(Held::Unsettled(format!(
                "a push to `{branch}` from the last few minutes may still be landing on its proposed commit"
            )));
        }
        if let Some(branch) = self.moved_layer(repo, branches).await? {
            return Ok(Held::Unsettled(format!(
                "`{branch}` moved since it was proposed"
            )));
        }
        // A merge made now is pinned to `sha`, so nothing landed on it since: there is nothing to turn off.
        let armed = match target {
            MergeTarget::Pull { merge_if_clean } => {
                self.enable_auto_merge(repo, node_id, sha, merge_if_clean)
                    .await?
            }
            MergeTarget::Stack(pulls) => {
                self.enable_stack_auto_merge(repo, node_id, pulls, branches)
                    .await?
            }
        };
        if armed == AutoMerge::Merged {
            return Ok(Held::Merged);
        }
        let doubt = match self.moved_layer(repo, branches).await {
            Ok(Some(branch)) => Some(format!("`{branch}` moved while it was being set to merge")),
            Ok(None) => match pushes
                .pushed_since(repo, &names, since, Duration::ZERO)
                .await
            {
                Ok(pushed) => pushed.map(|branch| {
                    format!("`{branch}` was pushed to while it was being set to merge")
                }),
                Err(e) => Some(format!("its pushes couldn't be checked ({e})")),
            },
            Err(e) => Some(format!("its branches couldn't be checked ({e})")),
        };
        let Some(doubt) = doubt else {
            return Ok(Held::Enabled);
        };
        let stacked = matches!(target, MergeTarget::Stack(_));
        match self
            .disable_pull_auto_merge_in(repo, node_id, stacked)
            .await
        {
            Ok(()) => Ok(Held::Unsettled(doubt)),
            Err(e) => bail!(
                "{doubt}, and auto-merge couldn't be turned off again ({e}): turn it off by hand"
            ),
        }
    }

    /// The first layer not at the commit it was proposed at.
    async fn moved_layer<'a>(
        &self,
        repo: &str,
        layers: &[(&'a str, &str)],
    ) -> anyhow::Result<Option<&'a str>> {
        for (branch, sha) in layers {
            if self.branch_sha(repo, branch).await? != *sha {
                return Ok(Some(branch));
            }
        }
        Ok(None)
    }

    /// Checks on a stack that's set to merge itself: `Done` once its top pull request is closed, merged or no longer
    /// set to merge, or the number of the first layer whose head moved from the commit it was proposed at. It doesn't
    /// turn auto-merge off: the watch keeps what it will tell first (ADR 38).
    pub async fn check_merging_stack(
        &self,
        repo: &str,
        layers: &[(u64, &str)],
    ) -> anyhow::Result<StackWatch> {
        let Some((top, _)) = layers.last() else {
            return Ok(StackWatch::Done);
        };
        let top_pull = self.pull(repo, *top).await?;
        if top_pull["state"] != "open" || top_pull["auto_merge"].is_null() {
            return Ok(StackWatch::Done);
        }
        // A layer seen to have moved is reported even if another couldn't be read: a lookup that fails only matters
        // when nothing moved.
        let mut unread = None;
        for (number, sha) in layers {
            let pull = if number == top {
                top_pull.clone()
            } else {
                match self.pull(repo, *number).await {
                    Ok(pull) => pull,
                    Err(e) => {
                        unread.get_or_insert(e);
                        continue;
                    }
                }
            };
            if pull["state"] == "open" && pull["head"]["sha"].as_str() != Some(*sha) {
                return Ok(StackWatch::Moved(*number));
            }
        }
        unread.map_or(Ok(StackWatch::Holding), Err)
    }

    /// The diff from `base` to the commit `sha`, as of their merge base. A commit, unlike a branch, can't move
    /// between being named and being read.
    pub async fn diff_to(&self, repo: &str, base: &str, sha: &str) -> anyhow::Result<String> {
        let range = format!("/compare/{}...{sha}", branch_in_path(base));
        Ok(self
            .repo_get(repo, &range, "application/vnd.github.diff")
            .await?
            .error_for_status()?
            .text()
            .await?)
    }

    /// A pull request as GitHub's REST API has it: its state, head and base, and node id.
    pub async fn pull(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        self.repo_json(repo, &format!("/pulls/{number}")).await
    }

    /// Marks a draft pull request, by its node id, ready for review.
    pub async fn mark_ready(&self, repo: &str, node_id: &str) -> anyhow::Result<()> {
        self.graphql(
            repo,
            "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { clientMutationId } }",
            json!({"id": node_id}),
        )
        .await
        .map(|_| ())
    }

    /// A stack's pull requests, bottom to top.
    pub async fn stack_members(&self, repo: &str, stack: u64) -> anyhow::Result<Vec<u64>> {
        let stack: Value = self.repo_json(repo, &format!("/stacks/{stack}")).await?;
        Ok(stack["pull_requests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pull| pull["number"].as_u64())
            .collect())
    }

    /// Links pull requests, bottom to top, into a stack; returns its number.
    pub async fn link_stack(&self, repo: &str, pulls: &[u64]) -> anyhow::Result<u64> {
        let body = self
            .repo_post(repo, "/stacks", &json!({"pull_requests": pulls}))
            .await?;
        body["number"]
            .as_u64()
            .context("GitHub returned no stack number")
    }

    /// Issues, not pull requests, updated since `since`, in `create_issue`'s result shape plus their `body`.
    pub async fn issues_since(
        &self,
        repo: &str,
        since: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Value>> {
        let since = since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let since = &since;
        let issues = all_pages(|page| async move {
            self.repo_json(
                repo,
                &format!("/issues?state=all&since={since}&per_page={PAGE}&page={page}"),
            )
            .await
        })
        .await?;
        Ok(issues
            .into_iter()
            .filter(|issue| issue["pull_request"].is_null())
            .map(|issue| json!({"url": issue["html_url"], "number": issue["number"], "body": issue["body"]}))
            .collect())
    }

    /// A repository's open issues, without pull requests, each as `{number, title, body, labels}` with its labels' names.
    pub async fn open_issues(&self, repo: &str) -> anyhow::Result<Vec<Value>> {
        let issues = all_pages(|page| async move {
            self.repo_json(
                repo,
                &format!("/issues?state=open&per_page={PAGE}&page={page}"),
            )
            .await
        })
        .await?;
        Ok(issues
            .into_iter()
            .filter(|issue| issue["pull_request"].is_null())
            .map(|issue| {
                let labels: Vec<&Value> = issue["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|label| &label["name"])
                    .collect();
                json!({"number": issue["number"], "title": issue["title"], "body": issue["body"], "labels": labels})
            })
            .collect())
    }

    /// An issue's title and body as they are now, `{title, body}`; a missing body is empty.
    pub async fn issue(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        let issue: Value = self.repo_json(repo, &format!("/issues/{number}")).await?;
        Ok(json!({
            "title": issue["title"].as_str().unwrap_or_default(),
            "body": issue["body"].as_str().unwrap_or_default(),
        }))
    }

    /// An issue or pull request as GitHub's REST API has it: `state`, `state_reason`, and `pull_request.merged_at` for a
    /// pull request.
    pub async fn issue_state(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        self.repo_json(repo, &format!("/issues/{number}")).await
    }

    pub async fn create_issue(&self, repo: &str, payload: &Value) -> anyhow::Result<Value> {
        let body = self.repo_post(repo, "/issues", payload).await?;
        Ok(json!({"url": body["html_url"], "number": body["number"]}))
    }

    /// Changes an issue's fields: `title`, `body`, `state`, `state_reason`, as given.
    pub async fn update_issue(&self, repo: &str, number: u64, patch: &Value) -> anyhow::Result<()> {
        self.repo_send(
            reqwest::Method::PATCH,
            repo,
            &format!("/issues/{number}"),
            Some(patch),
        )
        .await
        .map(|_| ())
    }

    pub async fn comment_on_issue(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> anyhow::Result<()> {
        self.repo_post(
            repo,
            &format!("/issues/{number}/comments"),
            &json!({"body": body}),
        )
        .await
        .map(|_| ())
    }

    /// The bodies of an issue's comments, oldest first.
    pub async fn issue_comments(&self, repo: &str, number: u64) -> anyhow::Result<Vec<String>> {
        let comments = all_pages(|page| async move {
            self.repo_json(
                repo,
                &format!("/issues/{number}/comments?per_page={PAGE}&page={page}"),
            )
            .await
        })
        .await?;
        Ok(comments
            .iter()
            .filter_map(|c| c["body"].as_str().map(str::to_owned))
            .collect())
    }

    pub async fn add_labels(&self, repo: &str, number: u64, labels: &[&str]) -> anyhow::Result<()> {
        self.repo_post(
            repo,
            &format!("/issues/{number}/labels"),
            &json!({"labels": labels}),
        )
        .await
        .map(|_| ())
    }

    /// Takes a label off an issue; one it doesn't have is fine.
    pub async fn remove_label(&self, repo: &str, number: u64, label: &str) -> anyhow::Result<()> {
        let path = format!("/issues/{number}/labels/{}", branch_in_path(label));
        match self
            .repo_send(reqwest::Method::DELETE, repo, &path, None)
            .await
        {
            Err(e) if e.to_string().contains("404") => Ok(()),
            other => other.map(|_| ()),
        }
    }

    /// Creates the labels in `names` that `repo` doesn't have yet.
    pub async fn ensure_labels(&self, repo: &str, names: &[&str]) -> anyhow::Result<()> {
        let mut existing: Vec<String> = all_pages(|page| async move {
            self.repo_json(repo, &format!("/labels?per_page={PAGE}&page={page}"))
                .await
        })
        .await?
        .iter()
        .filter_map(|l| l["name"].as_str().map(str::to_lowercase))
        .collect();
        for name in names {
            if !existing.contains(&name.to_lowercase()) {
                self.repo_post(repo, "/labels", &json!({"name": name, "color": "ededed"}))
                    .await
                    .with_context(|| format!("creating the label {name}"))?;
                existing.push(name.to_lowercase());
            }
        }
        Ok(())
    }
}

/// What GitHub says of a user's personal access token (ADR 28): whose it is, when it expires, and which
/// repositories it reaches.
#[derive(Debug, PartialEq)]
pub struct UserToken {
    pub login: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub repositories: Vec<String>,
    /// Of those, the ones GitHub says the token's user can push to (`permissions.push`), so a picker can offer them
    /// first (#352). Where a fine-grained token narrows further than the user's role, it's an upper bound: a
    /// repository not in it can't be pushed to either way.
    pub writable: Vec<String>,
    /// More than [`MAX_LISTED_PAGES`] pages of them, so the list stops short.
    pub more_repositories: bool,
}

/// How many pages of a token's repositories are listed.
const MAX_LISTED_PAGES: usize = 10;

/// The `github-authentication-token-expiration` header, e.g. `2026-11-27 12:00:00 UTC` or `… +0100`.
fn token_expiry(header: &str) -> Option<DateTime<Utc>> {
    let header = header.trim();
    DateTime::parse_from_str(header, "%Y-%m-%d %H:%M:%S %z")
        .map(|at| at.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(header.strip_suffix(" UTC")?, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|at| at.and_utc())
        })
}

/// Asks GitHub about a user's token. `Ok(Err(_))` is GitHub refusing it, with a reason for the user.
pub async fn inspect_user_token(
    http: &reqwest::Client,
    api: &str,
    token: &str,
) -> anyhow::Result<Result<UserToken, String>> {
    let get = |path: String| {
        http.get(format!("{api}{path}"))
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, "sloppod")
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .send()
    };
    let user = get("/user".into()).await?;
    if matches!(
        user.status(),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return Ok(Err(
            "GitHub refused the token: it's wrong, expired or revoked".into(),
        ));
    }
    let user = user.error_for_status()?;
    let expires_at = user
        .headers()
        .get("github-authentication-token-expiration")
        .and_then(|h| h.to_str().ok())
        .and_then(token_expiry);
    let login = user.json::<Value>().await?["login"]
        .as_str()
        .context("GitHub's /user has no login")?
        .to_owned();
    let mut repositories = Vec::new();
    let mut writable = Vec::new();
    let mut more_repositories = false;
    for page in 1..=MAX_LISTED_PAGES + 1 {
        if page > MAX_LISTED_PAGES {
            more_repositories = true;
            break;
        }
        let items: Vec<Value> = get(format!("/user/repos?per_page={PAGE}&page={page}"))
            .await?
            .error_for_status()?
            .json()
            .await?;
        let last = items.len() < PAGE;
        for repo in &items {
            let Some(full_name) = repo["full_name"].as_str() else {
                continue;
            };
            repositories.push(full_name.to_owned());
            if repo["permissions"]["push"].as_bool() == Some(true) {
                writable.push(full_name.to_owned());
            }
        }
        if last {
            break;
        }
    }
    Ok(Ok(UserToken {
        login,
        expires_at,
        repositories,
        writable,
        more_repositories,
    }))
}

/// A payload's `body` (a pull request's description, an issue's body, a comment) without agents' credits.
fn without_agent_credits_in(payload: &Value) -> Value {
    let mut payload = payload.clone();
    if let Some(body) = payload.get_mut("body")
        && let Some(text) = body.as_str()
    {
        *body = json!(without_agent_credits(text));
    }
    payload
}

/// The message a pull request merges with when auto-merge merges it: its title with its number, as GitHub's default
/// headline has it, and its description, without the co-author trailers GitHub's default body adds or credits an agent
/// wrote into it.
fn merge_message(pull: &Value) -> (String, String) {
    let title = pull["title"].as_str().unwrap_or_default();
    let headline = match pull["number"].as_u64() {
        Some(number) => format!("{title} (#{number})"),
        None => title.to_owned(),
    };
    let body = without_agent_credits(pull["body"].as_str().unwrap_or_default());
    (headline, body.trim().to_owned())
}

/// What sloppod writes to GitHub carries no credits an agent added for itself ("Co-Authored-By: Claude …",
/// "Generated with Claude Code"), whatever the agent wrote: the owner decides how their work is attributed.
pub fn without_agent_credits(text: &str) -> String {
    let credit = |line: &str| {
        let line = line.trim().to_ascii_lowercase();
        (line.starts_with("co-authored-by:")
            && (line.contains("anthropic.com") || line.contains("claude")))
            || {
                // The footer alone on its line, with or without its emoji and link; not prose about it.
                let footer = line.trim_start_matches('🤖').trim_start();
                footer == "generated with claude code"
                    || footer == "generated with [claude code]"
                    || (footer.starts_with("generated with [claude code](")
                        && footer.ends_with(')'))
            }
    };
    if !text.lines().any(credit) {
        return text.to_owned();
    }
    let kept: Vec<&str> = text.lines().filter(|line| !credit(line)).collect();
    kept.join("\n").trim_end().to_owned()
}

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};

    use super::*;

    /// A fake GitHub for a user's token: `github_pat_good` is octo's, expiring at the end of November, and
    /// reaches `repos` repositories, every other one of which it can push to; any other token is refused.
    pub async fn user_github(repos: usize) -> String {
        async fn user(
            headers: axum::http::HeaderMap,
        ) -> Result<impl axum::response::IntoResponse, StatusCode> {
            if headers.get("authorization").and_then(|h| h.to_str().ok())
                != Some("Bearer github_pat_good")
            {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Ok((
                [(
                    "github-authentication-token-expiration",
                    "2026-11-30 12:00:00 UTC",
                )],
                Json(json!({"login": "octo"})),
            ))
        }
        let router =
            Router::new().route("/user", get(user)).route(
                "/user/repos",
                get(
                    move |axum::extract::Query(page): axum::extract::Query<
                        HashMap<String, usize>,
                    >| async move {
                        let (per_page, page) = (page["per_page"], page["page"]);
                        let names: Vec<Value> = ((page - 1) * per_page
                            ..(page * per_page).min(repos))
                            .map(|n| {
                                json!({
                                    "full_name": format!("octo/r{n}"),
                                    "permissions": {"push": n % 2 == 0},
                                })
                            })
                            .collect();
                        Json(names)
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        api
    }

    #[tokio::test]
    async fn a_user_token_is_known_by_its_account_expiry_and_repositories() {
        let api = user_github(150).await;
        let http = reqwest::Client::new();
        let token = inspect_user_token(&http, &api, "github_pat_good")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token.login, "octo");
        assert_eq!(
            token.expires_at,
            Some("2026-11-30T12:00:00Z".parse().unwrap())
        );
        assert_eq!(token.repositories.len(), 150);
        assert_eq!(token.repositories[149], "octo/r149");
        // Which of them it can push to, as GitHub reports the user's role (#352).
        assert_eq!(token.writable.len(), 75);
        assert!(token.writable.contains(&"octo/r0".to_owned()));
        assert!(!token.writable.contains(&"octo/r1".to_owned()));
        assert!(!token.more_repositories);

        let refused = inspect_user_token(&http, &api, "github_pat_revoked")
            .await
            .unwrap();
        assert!(refused.unwrap_err().contains("refused"));

        let many = inspect_user_token(&http, &user_github(5_000).await, "github_pat_good")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(many.repositories.len(), MAX_LISTED_PAGES * PAGE);
        assert_eq!(many.writable.len(), MAX_LISTED_PAGES * PAGE / 2);
        assert!(many.more_repositories);
    }

    #[test]
    fn reads_a_tokens_expiry() {
        let at: DateTime<Utc> = "2026-11-30T12:00:00Z".parse().unwrap();
        assert_eq!(token_expiry("2026-11-30 12:00:00 UTC"), Some(at));
        assert_eq!(token_expiry("2026-11-30 13:00:00 +0100"), Some(at));
        assert_eq!(token_expiry("soon"), None);
    }

    /// Installation of `o/other`, which never changes.
    const OTHER: u64 = 10;

    /// A fake GitHub: `o/r` and `o/r2` are on the current installation, `o/other` on [`OTHER`], other
    /// repositories have none.
    #[derive(Default)]
    pub struct Fake {
        installation: AtomicU64,
        lookups: AtomicUsize,
        mints: AtomicUsize,
        /// Each mint's installation and request body.
        pub minted: Mutex<Vec<(u64, Value)>>,
        /// Holds each mint until this many are in flight at once.
        rendezvous: Option<tokio::sync::Barrier>,
        /// Open pull requests of `o/r`: number, head branch, and whether auto-merge is on.
        pulls: Mutex<Vec<(u64, &'static str, bool)>>,
        /// Stacks of `o/r` by number, with their pull requests bottom to top; None for a repository without them.
        stacks: Option<Vec<(u64, Vec<u64>)>>,
        /// Branch heads of `o/r`.
        heads: Mutex<HashMap<String, String>>,
        /// Head lookups fail while any pull request has auto-merge on.
        heads_fail_once_merging: bool,
        /// Pull requests of `o/r` that are merged.
        merged: Mutex<Vec<u64>>,
        /// Pull requests whose lookup fails.
        failing: Mutex<Vec<u64>>,
        /// Node ids of the pull requests marked ready for review.
        readied: Mutex<Vec<String>>,
        /// The variables of each mutation turning auto-merge on.
        auto_merges: Mutex<Vec<Value>>,
        /// Pull requests whose required checks have passed, so GitHub refuses to set auto-merge on them.
        clean: Mutex<Vec<u64>>,
        /// Each pull request merged at once (its number) and what the merge asked for.
        merged_now: Mutex<Vec<(u64, Value)>>,
        /// Each stack merged in the background (its top's number) and what the merge asked for.
        merged_async: Mutex<Vec<(u64, Value)>>,
        /// A branch moved to a commit as a stack is merged in the background, once.
        moves_on_merge: Mutex<Option<(String, String)>>,
        /// Merges in the background fail.
        async_merge_fails: bool,
        /// The App is installed nowhere: its installations are an empty list.
        pub uninstalled: bool,
        /// Whether each read of a user came with a token.
        pub user_reads_authorized: Mutex<Vec<bool>>,
        /// The current installation has no public repository; otherwise `o/site` is one.
        pub all_private: bool,
        /// How many more private repositories, `p<n>`, come between `o/r2` and `o/site`.
        pub more_private: usize,
        /// Commits on GitHub, each with its parents, which comparisons walk; any other commit isn't there.
        pub commits: Mutex<HashMap<String, Vec<String>>>,
        /// Workflow runs of `o/r` by id: their head branch and the repository it's in.
        pub runs: Mutex<HashMap<u64, (String, String)>>,
        /// Jobs of `o/r` by id, with the run each is part of.
        pub jobs: Mutex<HashMap<u64, u64>>,
        /// The installations have `actions: write`.
        pub actions: std::sync::atomic::AtomicBool,
    }

    impl Fake {
        /// The pull requests of the stack `number` is in, from the bottom up to it; None if it's in none.
        fn stack_below(&self, number: u64) -> Option<Vec<u64>> {
            let (_, members) = self
                .stacks
                .iter()
                .flatten()
                .find(|(_, members)| members.contains(&number))?;
            let at = members.iter().position(|n| *n == number)?;
            Some(members[..=at].to_vec())
        }

        /// Adds an open pull request of `o/r` from `head`.
        pub fn open_pull(&self, number: u64, head: &'static str) {
            self.pulls.lock().unwrap().push((number, head, false));
        }

        /// Points a branch of `o/r` at `sha`.
        pub fn set_head(&self, branch: &str, sha: &str) {
            self.heads
                .lock()
                .unwrap()
                .insert(branch.to_owned(), sha.to_owned());
        }

        /// Adds commits to GitHub, each child after its parent.
        pub fn add_commits(&self, commits: &[(&str, &[&str])]) {
            let mut known = self.commits.lock().unwrap();
            for (sha, parents) in commits {
                known.insert(
                    (*sha).to_owned(),
                    parents.iter().map(|p| (*p).to_owned()).collect(),
                );
            }
        }
    }

    async fn compare(
        State(fake): State<Arc<Fake>>,
        Path((_, _, range)): Path<(String, String, String)>,
    ) -> Result<Json<Value>, StatusCode> {
        let (base, head) = range.split_once("...").ok_or(StatusCode::NOT_FOUND)?;
        let known = fake.commits.lock().unwrap();
        if !known.contains_key(base) || !known.contains_key(head) {
            return Err(StatusCode::NOT_FOUND);
        }
        let mut walk = vec![head.to_owned()];
        let mut seen = std::collections::HashSet::new();
        while let Some(sha) = walk.pop() {
            if sha == base {
                let status = if head == base { "identical" } else { "ahead" };
                return Ok(Json(json!({"status": status})));
            }
            if seen.insert(sha.clone()) {
                walk.extend(known.get(&sha).into_iter().flatten().cloned());
            }
        }
        Ok(Json(json!({"status": "diverged"})))
    }

    async fn installations(
        State(fake): State<Arc<Fake>>,
        axum::extract::Query(page): axum::extract::Query<HashMap<String, usize>>,
    ) -> Json<Value> {
        if fake.uninstalled || page.get("page").copied().unwrap_or(1) > 1 {
            return Json(json!([]));
        }
        Json(json!([{"id": fake.installation.load(Ordering::SeqCst)}]))
    }

    /// The current installation's repositories, a page at a time.
    async fn installation_repositories(
        State(fake): State<Arc<Fake>>,
        axum::extract::Query(page): axum::extract::Query<HashMap<String, usize>>,
    ) -> Json<Value> {
        let mut repos = vec![
            json!({"name": "r", "private": true}),
            json!({"name": "r2", "private": true}),
        ];
        repos.extend(
            (0..fake.more_private).map(|n| json!({"name": format!("p{n}"), "private": true})),
        );
        if !fake.all_private {
            repos.push(json!({"name": "site", "private": false}));
        }
        let (per_page, page) = (page["per_page"], page["page"]);
        let repos: Vec<Value> = repos
            .into_iter()
            .skip((page - 1) * per_page)
            .take(per_page)
            .collect();
        Json(json!({"repositories": repos}))
    }

    async fn commit(
        State(fake): State<Arc<Fake>>,
        Path((_, _, reference)): Path<(String, String, String)>,
    ) -> Result<Json<Value>, StatusCode> {
        if fake.heads_fail_once_merging && fake.pulls.lock().unwrap().iter().any(|p| p.2) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let heads = fake.heads.lock().unwrap();
        heads
            .get(&reference)
            .map(|sha| Json(json!({"sha": sha})))
            .ok_or(StatusCode::NOT_FOUND)
    }

    /// A branch of `o/r`: one with a head ([`Fake::set_head`]) or an open pull request's.
    async fn branch(
        State(fake): State<Arc<Fake>>,
        Path((_, _, branch)): Path<(String, String, String)>,
    ) -> Result<Json<Value>, StatusCode> {
        let known = fake.heads.lock().unwrap().contains_key(&branch)
            || fake.pulls.lock().unwrap().iter().any(|p| p.1 == branch);
        known
            .then(|| Json(json!({"name": branch})))
            .ok_or(StatusCode::NOT_FOUND)
    }

    fn pull_json(&(number, head, auto_merge): &(u64, &str, bool)) -> Value {
        json!({
            "number": number,
            "state": "open",
            "node_id": format!("PR{number}"),
            "head": {"ref": head, "repo": {"full_name": "o/r"}},
            "base": {"ref": "main"},
            "title": format!("Pull request {number}"),
            "user": {"login": "renovate[bot]"},
            "html_url": format!("https://github.com/o/r/pull/{number}"),
            "auto_merge": if auto_merge { json!({"merge_method": "squash"}) } else { Value::Null },
        })
    }

    async fn pulls(
        State(fake): State<Arc<Fake>>,
        axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
    ) -> Json<Value> {
        let head = query
            .get("head")
            .and_then(|h| h.split_once(':'))
            .map(|(_, b)| b.to_owned());
        let pulls = fake.pulls.lock().unwrap();
        Json(json!(
            pulls
                .iter()
                .filter(|p| head.as_deref().is_none_or(|h| h == p.1))
                .map(pull_json)
                .collect::<Vec<_>>()
        ))
    }

    async fn pull(
        State(fake): State<Arc<Fake>>,
        Path((_, _, number)): Path<(String, String, u64)>,
    ) -> Result<Json<Value>, StatusCode> {
        if fake.failing.lock().unwrap().contains(&number) {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let mut pull = {
            let pulls = fake.pulls.lock().unwrap();
            pulls
                .iter()
                .find(|p| p.0 == number)
                .map(pull_json)
                .ok_or(StatusCode::NOT_FOUND)?
        };
        let branch = pull["head"]["ref"].as_str().unwrap_or_default().to_owned();
        if let Some(sha) = fake.heads.lock().unwrap().get(&branch) {
            pull["head"]["sha"] = json!(sha);
        }
        if fake.merged.lock().unwrap().contains(&number) {
            pull["state"] = json!("closed");
        }
        Ok(Json(pull))
    }

    fn stack_json(number: u64, members: &[u64]) -> Value {
        json!({"number": number, "pull_requests": members.iter().map(|n| json!({"number": n})).collect::<Vec<_>>()})
    }

    async fn stacks(
        State(fake): State<Arc<Fake>>,
        axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
    ) -> Result<Json<Value>, StatusCode> {
        let stacks = fake.stacks.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let pull: Option<u64> = query.get("pull_request").and_then(|p| p.parse().ok());
        Ok(Json(json!(
            stacks
                .iter()
                .filter(|(_, members)| pull.is_none_or(|p| members.contains(&p)))
                .map(|(number, members)| stack_json(*number, members))
                .collect::<Vec<_>>()
        )))
    }

    async fn stack(
        State(fake): State<Arc<Fake>>,
        Path((_, _, number)): Path<(String, String, u64)>,
    ) -> Result<Json<Value>, StatusCode> {
        let stacks = fake.stacks.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        stacks
            .iter()
            .find(|(n, _)| *n == number)
            .map(|(n, members)| Json(stack_json(*n, members)))
            .ok_or(StatusCode::NOT_FOUND)
    }

    /// #1 has a body; #2 has none, which GitHub gives as null.
    async fn issue(
        Path((_, _, number)): Path<(String, String, u64)>,
    ) -> Result<Json<Value>, StatusCode> {
        match number {
            1 => Ok(Json(
                json!({"number": 1, "title": "Flaky", "body": "It fails.\n"}),
            )),
            2 => Ok(Json(json!({"number": 2, "title": "Bare", "body": null}))),
            // Closed: as completed, as not planned; a pull request merged, and one closed unmerged.
            3 => Ok(Json(
                json!({"number": 3, "state": "closed", "state_reason": "completed"}),
            )),
            4 => Ok(Json(
                json!({"number": 4, "state": "closed", "state_reason": "not_planned"}),
            )),
            5 => Ok(Json(
                json!({"number": 5, "state": "closed", "pull_request": {"merged_at": "2026-10-29T12:00:00Z"}}),
            )),
            6 => Ok(Json(
                json!({"number": 6, "state": "closed", "pull_request": {"merged_at": null}}),
            )),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }

    /// The App, and its bot user.
    async fn app() -> Json<Value> {
        Json(
            json!({"slug": "sloppod-test", "events": ["pull_request", "issue_comment", "release", "workflow_run"]}),
        )
    }

    async fn bot(
        State(fake): State<Arc<Fake>>,
        headers: axum::http::HeaderMap,
        Path(login): Path<String>,
    ) -> Json<Value> {
        fake.user_reads_authorized
            .lock()
            .unwrap()
            .push(headers.contains_key("authorization"));
        Json(json!({"login": login, "id": 3}))
    }

    /// The user a token is for.
    async fn user() -> Json<Value> {
        Json(json!({"login": "ada", "id": 7}))
    }

    async fn repository() -> Json<Value> {
        Json(json!({"allow_squash_merge": true, "default_branch": "main"}))
    }

    /// Turns auto-merge on or off for the pull request whose node id the mutation names.
    async fn graphql(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> Json<Value> {
        let query = body["query"].as_str().unwrap_or_default();
        // A pull request by its node id, `PR<n>`, with an agent's credit in its description.
        if query.contains("node(id:") {
            let number: u64 = body["variables"]["id"]
                .as_str()
                .and_then(|id| id.strip_prefix("PR"))
                .and_then(|n| n.parse().ok())
                .unwrap_or_default();
            return Json(json!({"data": {"node": {
                "number": number,
                "title": format!("Pull {number}"),
                "body": format!("Does {number}.\n\nCo-Authored-By: Claude <noreply@anthropic.com>"),
            }}}));
        }
        let id = body["variables"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if query.contains("markPullRequestReadyForReview") {
            fake.readied.lock().unwrap().push(id);
            return Json(json!({"data": {}}));
        }
        let number: u64 = id
            .strip_prefix("PR")
            .and_then(|n| n.parse().ok())
            .unwrap_or_default();
        let on = query.contains("enablePullRequestAutoMerge");
        let include_stack = query.contains("includeStack: true");
        // What it covers: with `includeStack`, turning it on, the pull request and those below it in its stack, and
        // turning it off, the stack's request covering it, which this models as the whole stack; GitHub refuses a
        // stacked pull request on its own.
        let covered = match (fake.stack_below(number), include_stack) {
            (Some(below), true) if on => below,
            (Some(_), true) => fake
                .stacks
                .iter()
                .flatten()
                .find(|(_, members)| members.contains(&number))
                .map(|(_, members)| members.clone())
                .unwrap_or_default(),
            (Some(_), false) => {
                return Json(
                    json!({"errors": [{"message": "Auto-merge is not supported for stacked pull requests."}]}),
                );
            }
            (None, _) => vec![number],
        };
        if on {
            let clean = fake.clean.lock().unwrap();
            if covered.iter().all(|n| clean.contains(n)) {
                let message = if include_stack {
                    "Auto-merge is not needed because all requested pull requests are already mergeable"
                } else {
                    "Pull request Pull request is in clean status"
                };
                return Json(json!({"errors": [{"message": message}]}));
            }
            let mut variables = body["variables"].clone();
            variables["include_stack"] = json!(include_stack);
            fake.auto_merges.lock().unwrap().push(variables);
        }
        for pull in fake.pulls.lock().unwrap().iter_mut() {
            if covered.contains(&pull.0) {
                pull.2 = on;
            }
        }
        Json(json!({"data": {}}))
    }

    /// Merges a stack, the pull request named and those below it, in the background; its result is merged once
    /// asked for (`merge_result`), unless [`Fake::async_merge_fails`].
    async fn merge_async(
        State(fake): State<Arc<Fake>>,
        Path((_, _, number)): Path<(String, String, u64)>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        fake.merged_async
            .lock()
            .unwrap()
            .push((number, body.clone()));
        if let Some((branch, sha)) = fake.moves_on_merge.lock().unwrap().take() {
            fake.set_head(&branch, &sha);
        }
        let covered = fake.stack_below(number).unwrap_or(vec![number]);
        fake.merged.lock().unwrap().extend(covered);
        (
            StatusCode::ACCEPTED,
            Json(json!({"status": "pending", "details": {
                "message": "Merge request enqueued.",
                "uuid": format!("u{number}"),
                "merge_method": body["merge_method"],
                "merge_action": "default",
                "expected_head_sha": body["sha"],
            }})),
        )
    }

    async fn merge_result(State(fake): State<Arc<Fake>>) -> Json<Value> {
        if fake.async_merge_fails {
            return Json(
                json!({"status": "failed", "details": {"message": "Required status checks are failing"}}),
            );
        }
        Json(json!({"status": "merged", "details": {"message": "Merged", "sha": "m"}}))
    }

    /// Merges a pull request at once.
    async fn merge_now(
        State(fake): State<Arc<Fake>>,
        Path((_, _, number)): Path<(String, String, u64)>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        fake.merged_now.lock().unwrap().push((number, body));
        Json(json!({"merged": true}))
    }

    async fn installation(
        State(fake): State<Arc<Fake>>,
        Path((owner, name)): Path<(String, String)>,
    ) -> Result<Json<Value>, StatusCode> {
        fake.lookups.fetch_add(1, Ordering::SeqCst);
        let id = match (owner.to_lowercase().as_str(), name.to_lowercase().as_str()) {
            ("o", "r" | "r2") => fake.installation.load(Ordering::SeqCst),
            ("o", "other") => OTHER,
            _ => return Err(StatusCode::NOT_FOUND),
        };
        let mut permissions = json!({
            "contents": "write",
            "issues": "write",
            "metadata": "read",
            "pull_requests": "write",
            "workflows": "write",
        });
        if fake.actions.load(Ordering::SeqCst) {
            permissions["actions"] = json!("write");
        }
        Ok(Json(json!({"id": id, "permissions": permissions})))
    }

    async fn workflow_run(
        State(fake): State<Arc<Fake>>,
        Path((_, _, id)): Path<(String, String, u64)>,
    ) -> Result<Json<Value>, StatusCode> {
        let runs = fake.runs.lock().unwrap();
        let (branch, repo) = runs.get(&id).ok_or(StatusCode::NOT_FOUND)?;
        Ok(Json(
            json!({"id": id, "head_branch": branch, "head_repository": {"full_name": repo}}),
        ))
    }

    async fn workflow_job(
        State(fake): State<Arc<Fake>>,
        Path((_, _, id)): Path<(String, String, u64)>,
    ) -> Result<Json<Value>, StatusCode> {
        let run = *fake
            .jobs
            .lock()
            .unwrap()
            .get(&id)
            .ok_or(StatusCode::NOT_FOUND)?;
        Ok(Json(json!({"id": id, "run_id": run})))
    }

    async fn mint(
        State(fake): State<Arc<Fake>>,
        Path(id): Path<u64>,
        Json(body): Json<Value>,
    ) -> Result<Json<Value>, StatusCode> {
        fake.mints.fetch_add(1, Ordering::SeqCst);
        fake.minted.lock().unwrap().push((id, body));
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(rendezvous) = &fake.rendezvous {
            tokio::time::timeout(Duration::from_secs(2), rendezvous.wait())
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        if id != fake.installation.load(Ordering::SeqCst) && id != OTHER {
            return Err(StatusCode::NOT_FOUND);
        }
        let expires = Utc::now() + chrono::Duration::hours(1);
        Ok(Json(
            json!({"token": format!("token-{id}"), "expires_at": expires}),
        ))
    }

    pub async fn fake_github() -> (Arc<Fake>, GitHubApp) {
        serve(Fake::default()).await
    }

    pub async fn serve(fake: Fake) -> (Arc<Fake>, GitHubApp) {
        let fake = Arc::new(fake);
        fake.installation.store(1, Ordering::SeqCst);
        let router = Router::new()
            .route("/repos/{owner}/{name}/installation", get(installation))
            .route("/app/installations/{id}/access_tokens", post(mint))
            .route("/app/installations", get(installations))
            .route("/installation/repositories", get(installation_repositories))
            .route("/repos/{owner}/{name}", get(repository))
            .route("/repos/{owner}/{name}/pulls", get(pulls))
            .route("/repos/{owner}/{name}/pulls/{number}", get(pull))
            .route("/repos/{owner}/{name}/pulls/{number}/merge", put(merge_now))
            .route(
                "/repos/{owner}/{name}/pulls/{number}/merge-async",
                put(merge_async),
            )
            .route(
                "/repos/{owner}/{name}/pulls/{number}/merge-async/{uuid}",
                get(merge_result),
            )
            .route("/repos/{owner}/{name}/stacks", get(stacks))
            .route("/repos/{owner}/{name}/stacks/{number}", get(stack))
            .route("/repos/{owner}/{name}/branches/{*branch}", get(branch))
            .route("/repos/{owner}/{name}/commits/{*reference}", get(commit))
            .route("/repos/{owner}/{name}/issues/{number}", get(issue))
            .route("/repos/{owner}/{name}/compare/{*range}", get(compare))
            .route("/repos/{owner}/{name}/actions/runs/{id}", get(workflow_run))
            .route("/repos/{owner}/{name}/actions/jobs/{id}", get(workflow_job))
            .route("/graphql", post(graphql))
            .route("/user", get(user))
            .route("/app", get(app))
            .route("/users/{login}", get(bot))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256).unwrap();
        let app = GitHubApp::with_api(&api, "1".into(), key.serialize_pem().as_bytes()).unwrap();
        (fake, app)
    }

    /// The stack #7 of three layers, the top one set to merge the stack.
    fn stacked() -> Fake {
        Fake {
            pulls: Mutex::new(vec![
                (1, "s-1", false),
                (2, "s-2", false),
                (3, "s-3", true),
                (4, "other", true),
            ]),
            stacks: Some(vec![(7, vec![1, 2, 3])]),
            ..Fake::default()
        }
    }

    fn auto_merging(fake: &Fake) -> Vec<u64> {
        fake.pulls
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.2)
            .map(|p| p.0)
            .collect()
    }

    #[tokio::test]
    async fn reads_an_issue_as_it_is_now() {
        let (_, app) = fake_github().await;
        assert_eq!(
            app.issue("o/r", 1).await.unwrap(),
            json!({"title": "Flaky", "body": "It fails.\n"})
        );
        assert_eq!(
            app.issue("o/r", 2).await.unwrap(),
            json!({"title": "Bare", "body": ""})
        );
        assert!(app.issue("o/r", 99).await.is_err());
    }

    #[tokio::test]
    async fn marks_a_draft_ready_for_review_by_its_node_id() {
        let (fake, app) = serve(stacked()).await;
        app.mark_ready("o/r", "PR2").await.unwrap();
        assert_eq!(*fake.readied.lock().unwrap(), ["PR2"]);
        // Auto-merge isn't touched.
        assert_eq!(auto_merging(&fake), [3, 4]);
    }

    #[tokio::test]
    async fn a_push_to_any_layer_stops_the_stack_merging() {
        let (fake, app) = serve(stacked()).await;
        assert_eq!(app.disable_auto_merge("o/r", "s-1").await.unwrap(), [3]);
        assert_eq!(auto_merging(&fake), [4]);
    }

    #[tokio::test]
    async fn a_push_to_a_lower_layer_stops_a_stack_set_to_merge_as_a_whole() {
        let (fake, app) = serve(unmerged()).await;
        app.auto_merge_stack(
            "o/r",
            &merge(&[1, 2, 3]),
            &LocalPushes::default(),
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(auto_merging(&fake), [1, 2, 3]);
        // Turned off once, through the first layer it covers, for all of them.
        assert_eq!(app.disable_auto_merge("o/r", "s-2").await.unwrap(), [1]);
        assert!(auto_merging(&fake).is_empty());
    }

    #[tokio::test]
    async fn a_push_without_stacks_stops_its_own_pull_request() {
        let fake = Fake {
            pulls: Mutex::new(vec![(1, "s-1", true), (4, "other", true)]),
            stacks: None,
            ..Fake::default()
        };
        let (fake, app) = serve(fake).await;
        assert_eq!(app.disable_auto_merge("o/r", "s-1").await.unwrap(), [1]);
        assert_eq!(auto_merging(&fake), [4]);
    }

    #[tokio::test]
    async fn a_push_finds_its_pull_request_whatever_the_branch_is_called() {
        // Session branches can't have these characters, but the lookup must still ask about the branch pushed: an
        // unencoded `+` reads as a space and a `#` ends the URL, so the pull request would be missed.
        let fake = Fake {
            pulls: Mutex::new(vec![
                (1, "a+b", true),
                (2, "a b", true),
                (3, "c#d", true),
                (4, "c", true),
            ]),
            stacks: None,
            ..Fake::default()
        };
        let (fake, app) = serve(fake).await;
        assert_eq!(app.disable_auto_merge("o/r", "a+b").await.unwrap(), [1]);
        assert_eq!(app.disable_auto_merge("o/r", "c#d").await.unwrap(), [3]);
        assert_eq!(auto_merging(&fake), [2, 4]);
    }

    /// The unmerged stack #7 of three layers, each at the commit it was proposed at.
    fn unmerged() -> Fake {
        Fake {
            pulls: Mutex::new(vec![
                (1, "s-1", false),
                (2, "s-2", false),
                (3, "s-3", false),
            ]),
            stacks: Some(vec![(7, vec![1, 2, 3])]),
            heads: Mutex::new(
                [("s-1", "a"), ("s-2", "b"), ("s-3", "c")]
                    .into_iter()
                    .map(|(b, s)| (b.to_owned(), s.to_owned()))
                    .collect(),
            ),
            ..Fake::default()
        }
    }

    const LAYERS: &[(&str, &str)] = &[("s-1", "a"), ("s-2", "b"), ("s-3", "c")];

    fn merge<'a>(pulls: &'a [u64]) -> StackMerge<'a> {
        StackMerge {
            stack: 7,
            pulls,
            top_node_id: "PR3",
            layers: LAYERS,
        }
    }

    #[tokio::test]
    async fn a_stack_merges_only_with_exactly_its_proposed_layers() {
        let (fake, app) = serve(unmerged()).await;
        let pushes = LocalPushes::default();
        let since = Utc::now();
        // The upper two of an existing three-layer stack.
        assert!(
            app.auto_merge_stack("o/r", &merge(&[2, 3]), &pushes, since)
                .await
                .is_err()
        );
        assert!(auto_merging(&fake).is_empty());
        assert_eq!(
            app.auto_merge_stack("o/r", &merge(&[1, 2, 3]), &pushes, since)
                .await
                .unwrap(),
            AutoMerge::Set
        );
        // Set on the top for the whole stack.
        assert_eq!(auto_merging(&fake), [1, 2, 3]);
    }

    #[tokio::test]
    async fn auto_merge_merges_with_the_pull_request_s_own_title_and_description() {
        let (fake, app) = serve(Fake {
            stacks: None,
            ..unmerged()
        })
        .await;
        assert_eq!(
            app.enable_auto_merge("o/r", "PR3", "c", false)
                .await
                .unwrap(),
            AutoMerge::Set
        );
        // The title with its number, as GitHub's default headline; its description, without the agent's credit,
        // instead of GitHub's default body with every commit author as a co-author.
        let merges = fake.auto_merges.lock().unwrap();
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0]["headline"], "Pull 3 (#3)");
        assert_eq!(merges[0]["body"], "Does 3.");
        assert_eq!(merges[0]["method"], "SQUASH");
        assert_eq!(merges[0]["include_stack"], false);
    }

    #[tokio::test]
    async fn a_stack_s_auto_merge_covers_the_stack_with_each_layer_s_own_message() {
        let (fake, app) = serve(unmerged()).await;
        app.auto_merge_stack(
            "o/r",
            &merge(&[1, 2, 3]),
            &LocalPushes::default(),
            Utc::now(),
        )
        .await
        .unwrap();
        // The top's message would be every layer's: GitHub's own is kept for each.
        let merges = fake.auto_merges.lock().unwrap();
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0]["id"], "PR3");
        assert_eq!(merges[0]["head"], "c");
        assert_eq!(merges[0]["include_stack"], true);
        assert!(merges[0].get("headline").is_none());
        assert_eq!(merges[0]["method"], "SQUASH");
    }

    #[tokio::test]
    async fn a_stack_whose_layers_can_all_merge_is_merged_now_at_the_proposed_top() {
        let (fake, app) = serve(Fake {
            clean: Mutex::new(vec![1, 2, 3]),
            ..unmerged()
        })
        .await;
        assert_eq!(
            app.auto_merge_stack(
                "o/r",
                &merge(&[1, 2, 3]),
                &LocalPushes::default(),
                Utc::now()
            )
            .await
            .unwrap(),
            AutoMerge::Merged
        );
        assert!(fake.auto_merges.lock().unwrap().is_empty());
        assert!(fake.merged_now.lock().unwrap().is_empty());
        assert_eq!(
            *fake.merged_async.lock().unwrap(),
            [(3, json!({"sha": "c", "merge_method": "squash"}))]
        );
        assert_eq!(*fake.merged.lock().unwrap(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_stack_with_a_layer_still_waiting_on_its_checks_is_set_to_merge() {
        let (fake, app) = serve(Fake {
            clean: Mutex::new(vec![2, 3]),
            ..unmerged()
        })
        .await;
        assert_eq!(
            app.auto_merge_stack(
                "o/r",
                &merge(&[1, 2, 3]),
                &LocalPushes::default(),
                Utc::now()
            )
            .await
            .unwrap(),
            AutoMerge::Set
        );
        assert!(fake.merged_async.lock().unwrap().is_empty());
        assert_eq!(auto_merging(&fake), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_lower_layer_that_merged_at_another_commit_is_told() {
        let (fake, app) = serve(Fake {
            clean: Mutex::new(vec![1, 2, 3]),
            moves_on_merge: Mutex::new(Some(("s-1".into(), "a2".into()))),
            ..unmerged()
        })
        .await;
        let told = app
            .auto_merge_stack(
                "o/r",
                &merge(&[1, 2, 3]),
                &LocalPushes::default(),
                Utc::now(),
            )
            .await
            .unwrap_err();
        assert!(told.downcast_ref::<UnreviewedMerge>().is_some());
        let told = told.to_string();
        assert!(told.contains("#1 merged at a2"), "{told}");
        assert!(told.contains("wasn't all reviewed"), "{told}");
        assert_eq!(*fake.merged.lock().unwrap(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_stack_github_couldn_t_merge_says_why() {
        let (_, app) = serve(Fake {
            clean: Mutex::new(vec![1, 2, 3]),
            async_merge_fails: true,
            ..unmerged()
        })
        .await;
        let told = app
            .auto_merge_stack(
                "o/r",
                &merge(&[1, 2, 3]),
                &LocalPushes::default(),
                Utc::now(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            told.contains("Required status checks are failing"),
            "{told}"
        );
    }

    #[tokio::test]
    async fn a_pull_request_whose_checks_have_passed_merges_now_at_the_approved_head() {
        let (fake, app) = serve(Fake {
            clean: Mutex::new(vec![3]),
            stacks: None,
            ..unmerged()
        })
        .await;
        assert_eq!(
            app.enable_auto_merge("o/r", "PR3", "c", true)
                .await
                .unwrap(),
            AutoMerge::Merged
        );
        let merged = fake.merged_now.lock().unwrap().clone();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].0, 3);
        assert_eq!(
            merged[0].1,
            json!({"sha": "c", "merge_method": "squash", "commit_title": "Pull 3 (#3)", "commit_message": "Does 3."})
        );
        // One that still waits on its checks is set to merge, not merged.
        assert_eq!(
            app.enable_auto_merge("o/r", "PR2", "b", true)
                .await
                .unwrap(),
            AutoMerge::Set
        );
        assert_eq!(fake.merged_now.lock().unwrap().len(), 1);
        assert_eq!(fake.auto_merges.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_stack_s_top_isn_t_set_to_merge_or_merged_alone() {
        let (fake, app) = serve(Fake {
            clean: Mutex::new(vec![3]),
            ..unmerged()
        })
        .await;
        let refused = app.enable_auto_merge("o/r", "PR3", "c", true).await;
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("not supported for stacked pull requests")
        );
        assert!(fake.merged_now.lock().unwrap().is_empty());
        assert!(auto_merging(&fake).is_empty());
    }

    #[test]
    fn a_merge_message_without_a_description_is_its_title() {
        let (headline, body) =
            merge_message(&json!({"number": 12, "title": "Fix it", "body": null}));
        assert_eq!((headline.as_str(), body.as_str()), ("Fix it (#12)", ""));
    }

    #[tokio::test]
    async fn a_layer_that_moved_meanwhile_stops_the_stack_merging() {
        let (fake, app) = serve(unmerged()).await;
        let since = Utc::now();
        fake.heads.lock().unwrap().insert("s-1".into(), "a2".into());
        let refused = app
            .auto_merge_stack("o/r", &merge(&[1, 2, 3]), &LocalPushes::default(), since)
            .await;
        assert!(refused.unwrap_err().to_string().contains("s-1"));
        assert!(auto_merging(&fake).is_empty());
    }

    #[tokio::test]
    async fn a_push_let_through_meanwhile_stops_the_stack_merging() {
        let (fake, app) = serve(unmerged()).await;
        let pushes = LocalPushes::default();
        let since = Utc::now();
        // Let through after the stack started opening, its commits not on the branch yet.
        pushes.admit("O/R", "s-2", "b").await.unwrap();
        let refused = app
            .auto_merge_stack("o/r", &merge(&[1, 2, 3]), &pushes, since)
            .await;
        assert!(refused.unwrap_err().to_string().contains("s-2"));
        assert!(auto_merging(&fake).is_empty());
    }

    #[tokio::test]
    async fn a_recent_push_that_may_still_land_keeps_auto_merge_off() {
        let (fake, app) = serve(unmerged()).await;
        let pushes = LocalPushes::default();
        // Sent from `s-1`'s proposed commit before the stack started opening, and maybe still landing.
        pushes.admit("o/r", "s-1", "a").await.unwrap();
        let since = Utc::now();
        let refused = app
            .auto_merge_stack("o/r", &merge(&[1, 2, 3]), &pushes, since)
            .await;
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("may still be landing")
        );
        assert!(auto_merging(&fake).is_empty());

        // Long enough ago, with every layer at its proposed commit, it's fine.
        let settled = since + PUSH_SETTLE + Duration::from_secs(1);
        app.auto_merge_stack("o/r", &merge(&[1, 2, 3]), &pushes, settled)
            .await
            .unwrap();
        assert_eq!(auto_merging(&fake), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_push_from_an_earlier_commit_doesnt_hold_auto_merge_off() {
        let (fake, app) = serve(unmerged()).await;
        let pushes = LocalPushes::default();
        // The push that put `s-1` at its proposed commit `a`, sent from the commit before: it has landed, and if one
        // like it were still on its way, git would refuse it now that the branch is at `a`.
        pushes.admit("o/r", "s-1", "a0").await.unwrap();
        let since = Utc::now();
        app.auto_merge_stack("o/r", &merge(&[1, 2, 3]), &pushes, since)
            .await
            .unwrap();
        assert_eq!(auto_merging(&fake), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_failed_check_after_turning_auto_merge_on_turns_it_off() {
        let fake = Fake {
            heads_fail_once_merging: true,
            ..unmerged()
        };
        let (fake, app) = serve(fake).await;
        let refused = app
            .auto_merge_stack(
                "o/r",
                &merge(&[1, 2, 3]),
                &LocalPushes::default(),
                Utc::now(),
            )
            .await;
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("couldn't be checked")
        );
        assert!(auto_merging(&fake).is_empty());
    }

    const WATCHED: &[(u64, &str)] = &[(1, "a"), (2, "b"), (3, "c")];

    /// The stack #7, its top set to merge it.
    fn merging() -> Fake {
        let fake = unmerged();
        fake.pulls.lock().unwrap()[2].2 = true;
        fake
    }

    #[tokio::test]
    async fn a_merging_stack_holds_while_its_layers_do() {
        let (_, app) = serve(merging()).await;
        assert_eq!(
            app.check_merging_stack("o/r", WATCHED).await.unwrap(),
            StackWatch::Holding
        );
    }

    #[tokio::test]
    async fn a_moved_layer_stops_the_stack_merging() {
        let (fake, app) = serve(merging()).await;
        fake.heads.lock().unwrap().insert("s-1".into(), "a2".into());
        assert_eq!(
            app.check_merging_stack("o/r", WATCHED).await.unwrap(),
            StackWatch::Moved(1)
        );
        // Left on for the watch, which turns it off once it has kept what it will tell: for the whole stack, as
        // GitHub refuses it for a stacked pull request alone.
        assert_eq!(auto_merging(&fake), [3]);
        assert!(
            app.disable_pull_auto_merge_in("o/r", "PR3", false)
                .await
                .is_err()
        );
        app.disable_pull_auto_merge_in("o/r", "PR3", true)
            .await
            .unwrap();
        assert!(auto_merging(&fake).is_empty());
    }

    #[tokio::test]
    async fn a_moved_layer_stops_the_stack_merging_though_another_cant_be_read() {
        let (fake, app) = serve(merging()).await;
        fake.heads.lock().unwrap().insert("s-2".into(), "b2".into());
        fake.failing.lock().unwrap().push(1);
        assert_eq!(
            app.check_merging_stack("o/r", WATCHED).await.unwrap(),
            StackWatch::Moved(2)
        );
        assert_eq!(auto_merging(&fake), [3]);

        // With nothing seen to move, an unread layer is an error, and auto-merge stays on until the next look.
        let (fake, app) = serve(merging()).await;
        fake.failing.lock().unwrap().push(1);
        assert!(app.check_merging_stack("o/r", WATCHED).await.is_err());
        assert_eq!(auto_merging(&fake), [3]);
    }

    #[tokio::test]
    async fn watching_ends_once_the_stack_merged_or_stopped_merging() {
        let (fake, app) = serve(merging()).await;
        fake.merged.lock().unwrap().extend([1, 2, 3]);
        assert_eq!(
            app.check_merging_stack("o/r", WATCHED).await.unwrap(),
            StackWatch::Done
        );

        let (fake, app) = serve(unmerged()).await;
        fake.heads.lock().unwrap().insert("s-1".into(), "a2".into());
        assert_eq!(
            app.check_merging_stack("o/r", WATCHED).await.unwrap(),
            StackWatch::Done
        );
    }

    #[tokio::test]
    async fn reads_every_page_of_a_list() {
        let pages = [PAGE, PAGE, 5];
        let fetched = std::sync::Mutex::new(Vec::new());
        let items = all_pages(|page| {
            fetched.lock().unwrap().push(page);
            async move { Ok(vec![json!(page); pages[page - 1]]) }
        })
        .await
        .unwrap();
        assert_eq!(items.len(), 2 * PAGE + 5);
        assert_eq!(*fetched.lock().unwrap(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_mint() {
        let (fake, app) = fake_github().await;
        let tokens = futures::future::join_all((0..10).map(|_| app.token_for("o/r"))).await;
        assert!(tokens.iter().all(|t| t.as_deref().ok() == Some("token-1")));
        assert_eq!(fake.mints.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn branches_keep_their_meaning_in_urls() {
        assert_eq!(
            branch_in_path("sloppod/abcd1234-v1.2_x"),
            "sloppod/abcd1234-v1.2_x"
        );
        assert_eq!(branch_in_path("a#b+c d"), "a%23b%2Bc%20d");
        assert_eq!(
            query(&[("head", &head_ref("o/r", "a#b")), ("base", "m&x=1")]),
            "?head=o%3Aa%23b&base=m%26x%3D1"
        );
    }

    #[tokio::test]
    async fn an_open_pull_base_is_the_named_pull_requests_or_any_open_from_the_branch() {
        let (_, app) = serve(stacked()).await;
        let base = |branch: &'static str, pull: Option<u64>| {
            let app = &app;
            async move { app.open_pull_base("o/r", branch, pull).await.unwrap() }
        };
        assert_eq!(base("s-1", Some(1)).await.as_deref(), Some("main"));
        // #1 isn't from `other`, so the open one from it is.
        assert_eq!(base("other", Some(1)).await.as_deref(), Some("main"));
        assert_eq!(base("s-2", None).await.as_deref(), Some("main"));
        assert_eq!(base("nothing", Some(1)).await, None);
    }

    #[tokio::test]
    async fn installations_mint_independently() {
        let (_, app) = serve(Fake {
            rendezvous: Some(tokio::sync::Barrier::new(2)),
            ..Fake::default()
        })
        .await;
        let (r, other) = tokio::join!(app.token_for("o/r"), app.token_for("o/other"));
        assert_eq!(r.unwrap(), "token-1");
        assert_eq!(other.unwrap(), format!("token-{OTHER}"));
    }

    #[tokio::test]
    async fn remembers_repositories_without_an_installation() {
        let (fake, app) = fake_github().await;
        assert!(app.token_for("someone/public").await.is_err());
        assert!(app.token_for("someone/public").await.is_err());
        assert_eq!(fake.lookups.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn follows_a_reinstall() {
        let (fake, app) = fake_github().await;
        assert_eq!(app.token_for("o/r").await.unwrap(), "token-1");
        fake.installation.store(2, Ordering::SeqCst);
        app.tokens.lock().unwrap().clear();
        assert_eq!(app.token_for("o/r").await.unwrap(), "token-2");
    }

    #[tokio::test]
    async fn a_public_read_token_reaches_one_repository_metadata_only() {
        let metadata_of =
            |repo: &str| json!({"repositories": [repo], "permissions": {"metadata": "read"}});
        let (fake, app) = fake_github().await;
        assert_eq!(app.public_read_token().await.unwrap(), "token-1");
        app.public_read_token().await.unwrap();
        let minted = fake.minted.lock().unwrap().clone();
        // The full token lists the installation's repositories, for the runtime only; then one public read token,
        // from the cache the second time.
        assert_eq!(minted, vec![(1, json!({})), (1, metadata_of("site"))]);

        let (fake, app) = serve(Fake {
            all_private: true,
            ..Fake::default()
        })
        .await;
        app.public_read_token().await.unwrap();
        assert_eq!(fake.minted.lock().unwrap()[1], (1, metadata_of("r")));

        // A public repository past the first pages is still found.
        let (fake, app) = serve(Fake {
            more_private: 2 * PAGE,
            ..Fake::default()
        })
        .await;
        app.public_read_token().await.unwrap();
        assert_eq!(fake.minted.lock().unwrap()[1], (1, metadata_of("site")));

        let user = GitHubApp::for_user_with_api(API, "t".into(), "octo".into()).unwrap();
        assert!(user.public_read_token().await.is_err());
    }

    #[tokio::test]
    async fn a_token_that_must_last_longer_than_the_cached_ones_left_is_minted_afresh() {
        let (fake, app) = fake_github().await;
        app.public_read_token().await.unwrap();
        let minted = || fake.minted.lock().unwrap().len();
        let before = minted();
        // The fake's tokens last an hour.
        app.public_read_token_lasting(std::time::Duration::from_secs(50 * 60))
            .await
            .unwrap();
        assert_eq!(minted(), before, "the cached token lasts long enough");
        app.public_read_token_lasting(std::time::Duration::from_secs(2 * 60 * 60))
            .await
            .unwrap();
        assert_eq!(minted(), before + 1, "a new one for a longer need");
    }

    #[tokio::test]
    async fn session_tokens_cover_only_their_grants() {
        let (fake, app) = fake_github().await;
        app.read_token("O/R", &["O/R", "o/other", "o/r2"])
            .await
            .unwrap();
        app.push_token("o/r").await.unwrap();
        // Same scope as the first read, so it comes from the cache.
        app.read_token("o/r", &["o/r2", "o/r"]).await.unwrap();
        let minted = fake.minted.lock().unwrap().clone();
        assert_eq!(
            minted,
            vec![
                (
                    1,
                    json!({
                        "repositories": ["r", "r2"],
                        "permissions": {
                            "contents": "read",
                            "issues": "read",
                            "metadata": "read",
                            "pull_requests": "read",
                        },
                    })
                ),
                (
                    1,
                    json!({
                        "repositories": ["r"],
                        "permissions": {"contents": "write", "metadata": "read", "workflows": "write"},
                    })
                ),
            ]
        );
    }

    #[test]
    fn pushes_may_change_workflows_only_where_the_installation_can() {
        let installation = |workflows: Option<&str>| {
            let mut permissions = BTreeMap::from([
                ("contents".to_owned(), "write".to_owned()),
                ("metadata".to_owned(), "read".to_owned()),
            ]);
            if let Some(level) = workflows {
                permissions.insert("workflows".to_owned(), level.to_owned());
            }
            permissions
        };
        let contents = BTreeMap::from([
            ("contents".to_owned(), "write".to_owned()),
            ("metadata".to_owned(), "read".to_owned()),
        ]);
        let mut with_workflows = contents.clone();
        with_workflows.insert("workflows".to_owned(), "write".to_owned());
        assert_eq!(
            push_permissions(&installation(Some("write"))),
            with_workflows
        );
        assert_eq!(push_permissions(&installation(None)), contents);
        assert_eq!(push_permissions(&installation(Some("read"))), contents);
    }

    #[tokio::test]
    async fn runtime_tokens_have_the_whole_installation() {
        let (fake, app) = fake_github().await;
        app.token_for("o/r").await.unwrap();
        assert_eq!(*fake.minted.lock().unwrap(), vec![(1, json!({}))]);
    }

    #[tokio::test]
    async fn a_client_acting_as_a_user_uses_their_token_for_everything() {
        let user =
            GitHubApp::for_user_with_api("http://127.0.0.1:9", "github_pat_x".into(), "ada".into())
                .unwrap();
        assert_eq!(user.user_login(), Some("ada"));
        assert_eq!(user.token_for("o/r").await.unwrap(), "github_pat_x");
        assert_eq!(
            user.read_token("o/r", &["o/s"]).await.unwrap(),
            "github_pat_x"
        );
        assert_eq!(user.push_token("o/r").await.unwrap(), "github_pat_x");
        assert!(user.jwt().is_err(), "it never acts as the App");
    }

    #[tokio::test]
    async fn commits_with_a_users_token_are_by_their_noreply_address() {
        let (_, app) = fake_github().await;
        let user =
            GitHubApp::for_user_with_api(app.api(), "github_pat_x".into(), "ada".into()).unwrap();
        let identity = user.identity().await.unwrap();
        assert_eq!(identity.name, "ada");
        assert_eq!(identity.email, "7+ada@users.noreply.github.com");
    }

    #[tokio::test]
    async fn commits_by_the_app_are_by_its_bot_user() {
        let (fake, app) = fake_github().await;
        let identity = app.identity().await.unwrap();
        assert_eq!(identity.name, "sloppod-test[bot]");
        assert_eq!(
            identity.email,
            "3+sloppod-test[bot]@users.noreply.github.com"
        );
        assert_eq!(*fake.user_reads_authorized.lock().unwrap(), vec![true]);
    }

    #[tokio::test]
    async fn an_app_installed_nowhere_still_has_its_bot_user() {
        let (fake, app) = serve(Fake {
            uninstalled: true,
            ..Fake::default()
        })
        .await;
        let error = app.any_token().await.unwrap_err();
        assert!(error.is::<NoInstallations>(), "{error:#}");
        let identity = app.identity().await.unwrap();
        assert_eq!(identity.name, "sloppod-test[bot]");
        assert_eq!(*fake.user_reads_authorized.lock().unwrap(), vec![false]);
    }

    #[test]
    fn agents_credits_are_left_out() {
        let text = "Fixes the build.\n\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n";
        assert_eq!(without_agent_credits(text), "Fixes the build.");
        let plain = "Done.\nGenerated with Claude Code";
        assert_eq!(without_agent_credits(plain), "Done.");
        let kept = "Co-authored-by: Ada <ada@example.com>\nThanks to Claude Shannon.\nThe parser rejects files generated with \
                    Claude Code; steps follow.\n- It drops \"Generated with Claude Code\" lines.\n";
        assert_eq!(without_agent_credits(kept), kept);
        assert_eq!(
            without_agent_credits_in(
                &json!({"title": "T", "body": "B\nCo-authored-by: Claude <noreply@anthropic.com>"})
            ),
            json!({"title": "T", "body": "B"})
        );
    }

    /// A sealer's keys come from the default branch's head, never the session's branch (ADR 36).
    #[tokio::test]
    async fn reads_a_file_at_the_default_branchs_head() {
        use axum::extract::{Path, Query};
        use axum::http::StatusCode;
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;
        use std::collections::HashMap;

        const MAIN: &str = "0123456789abcdef0123456789abcdef01234567";
        async fn repository() -> Json<Value> {
            Json(json!({"default_branch": "main"}))
        }
        async fn commit(Path((_, _, reference)): Path<(String, String, String)>) -> String {
            assert_eq!(reference, "main");
            MAIN.to_owned()
        }
        async fn contents(
            Path((_, name, path)): Path<(String, String, String)>,
            Query(query): Query<HashMap<String, String>>,
        ) -> Response {
            match (name.as_str(), path.as_str(), query["ref"].as_str()) {
                ("r", ".sops.yaml", MAIN) => "on main".into_response(),
                ("r", ".sops.yaml", _) => "on another branch".into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
        let router = Router::new()
            .route("/repos/{owner}/{name}", get(repository))
            .route("/repos/{owner}/{name}/commits/{*reference}", get(commit))
            .route("/repos/{owner}/{name}/contents/{*path}", get(contents));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let app = GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap();
        assert_eq!(
            app.default_branch_file("o/r", ".sops.yaml").await.unwrap(),
            (
                "main".to_owned(),
                MAIN.to_owned(),
                Some(b"on main".to_vec())
            )
        );
        assert_eq!(
            app.default_branch_file("o/s", ".sops.yaml").await.unwrap(),
            ("main".to_owned(), MAIN.to_owned(), None)
        );
    }

    mod conflicts {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::extract::{Path, Query, State};
        use axum::http::StatusCode;
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;
        use axum::{Json, Router};

        use super::super::*;

        /// `main` is at `c1` and the head at `h1`, from their merge base `a0`; `f` is the file both may change.
        #[derive(Default)]
        struct Fake {
            /// Status of `c1...h1`.
            status: &'static str,
            ours: Vec<Value>,
            theirs: Vec<Value>,
            /// Blobs by sha, and `f` at `a0`.
            blobs: HashMap<&'static str, &'static [u8]>,
            original: &'static [u8],
            compares: AtomicUsize,
        }

        type Shared = State<Arc<Fake>>;

        async fn commit(Path((_, _, reference)): Path<(String, String, String)>) -> Json<Value> {
            let sha = if reference == "main" {
                "c1".to_owned()
            } else {
                reference
            };
            Json(json!({"sha": sha}))
        }

        async fn compare(
            State(fake): Shared,
            Path((_, _, range)): Path<(String, String, String)>,
        ) -> Json<Value> {
            fake.compares.fetch_add(1, Ordering::SeqCst);
            match range.as_str() {
                "c1...h1" => Json(json!({
                    "status": fake.status, "merge_base_commit": {"sha": "a0"}, "files": fake.theirs,
                })),
                "a0...c1" => Json(json!({"status": "ahead", "files": fake.ours})),
                other => panic!("unexpected comparison {other}"),
            }
        }

        async fn blob(
            State(fake): Shared,
            Path((_, _, sha)): Path<(String, String, String)>,
        ) -> Response {
            match fake.blobs.get(sha.as_str()) {
                Some(bytes) => bytes.to_vec().into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }

        async fn contents(
            State(fake): Shared,
            Path((_, _, path)): Path<(String, String, String)>,
            Query(query): Query<HashMap<String, String>>,
        ) -> Response {
            assert_eq!((path.as_str(), query["ref"].as_str()), ("f", "a0"));
            fake.original.to_vec().into_response()
        }

        async fn conflicts(repo: &str, fake: Fake) -> (Arc<Fake>, GitHubApp, Vec<String>) {
            let fake = Arc::new(fake);
            let router = Router::new()
                .route("/repos/{owner}/{name}/commits/{*reference}", get(commit))
                .route("/repos/{owner}/{name}/compare/{*range}", get(compare))
                .route("/repos/{owner}/{name}/git/blobs/{sha}", get(blob))
                .route("/repos/{owner}/{name}/contents/{*path}", get(contents))
                .with_state(fake.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await });
            let app = GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap();
            let found = app.conflicts(repo, "main", "h1").await.unwrap();
            (fake, app, found)
        }

        fn file(name: &str, status: &str, sha: &str) -> Value {
            json!({"filename": name, "status": status, "sha": sha})
        }

        const ORIGINAL: &[u8] = b"1\n2\n3\n4\n5\n6\n7\n8\n";

        /// Both sides change `f` (to blobs `o1` and `t1`), and `main` also changes `g`.
        fn both_change(ours: &'static [u8], theirs: &'static [u8]) -> Fake {
            Fake {
                status: "diverged",
                ours: vec![file("f", "modified", "o1"), file("g", "modified", "g1")],
                theirs: vec![file("f", "modified", "t1")],
                blobs: HashMap::from([("o1", ours), ("t1", theirs)]),
                original: ORIGINAL,
                ..Fake::default()
            }
        }

        // Each case its own repository: what's found is remembered by repository and commits.
        #[tokio::test]
        async fn changes_apart_merge_and_the_same_lines_changed_two_ways_conflict() {
            let apart = both_change(
                b"one\n2\n3\n4\n5\n6\n7\n8\n",
                // One line apart, as `git merge` merges them.
                b"1\n2\nthree\n4\n5\n6\n7\n8\n",
            );
            assert!(conflicts("o/apart", apart).await.2.is_empty());

            let same = both_change(b"one\n2\n3\n4\n5\n6\n7\n8\n", b"uno\n2\n3\n4\n5\n6\n7\n8\n");
            assert_eq!(conflicts("o/same", same).await.2, ["f"]);

            let binary = both_change(b"\0one", b"\0two");
            assert_eq!(conflicts("o/binary", binary).await.2, ["f"]);

            // Only its mode changed on one side, its content on the other: git takes the content.
            let mode = Fake {
                status: "diverged",
                ours: vec![file("f", "changed", "o1")],
                theirs: vec![file("f", "modified", "t1")],
                blobs: HashMap::from([("o1", &b"\0zero"[..]), ("t1", &b"\0one"[..])]),
                original: b"\0zero",
                ..Fake::default()
            };
            assert!(conflicts("o/mode", mode).await.2.is_empty());
        }

        #[tokio::test]
        async fn a_file_changed_on_one_side_or_the_same_way_on_both_merges() {
            let apart = Fake {
                status: "diverged",
                ours: vec![file("g", "modified", "g1")],
                theirs: vec![file("f", "modified", "t1")],
                ..Fake::default()
            };
            assert!(conflicts("o/disjoint", apart).await.2.is_empty());

            // No blobs to read: the same blob on both sides.
            let same = Fake {
                status: "diverged",
                ours: vec![file("f", "modified", "t1")],
                theirs: vec![file("f", "modified", "t1")],
                ..Fake::default()
            };
            assert!(conflicts("o/alike", same).await.2.is_empty());

            for status in ["ahead", "behind", "identical"] {
                let one_sided = Fake {
                    status,
                    theirs: vec![file("f", "modified", "t1")],
                    ..Fake::default()
                };
                let (fake, ..) = conflicts(&format!("o/{status}"), one_sided).await;
                assert_eq!(fake.compares.load(Ordering::SeqCst), 1, "{status}");
            }
        }

        #[tokio::test]
        async fn a_change_on_a_deleted_file_or_two_different_new_ones_conflict() {
            let deleted = Fake {
                status: "diverged",
                ours: vec![file("f", "removed", "o1")],
                theirs: vec![file("f", "modified", "t1")],
                ..Fake::default()
            };
            assert_eq!(conflicts("o/deleted", deleted).await.2, ["f"]);

            let added = Fake {
                status: "diverged",
                ours: vec![file("f", "added", "o1")],
                theirs: vec![file("f", "added", "t1")],
                blobs: HashMap::from([("o1", &b"one\n"[..]), ("t1", &b"two\n"[..])]),
                ..Fake::default()
            };
            assert_eq!(conflicts("o/added", added).await.2, ["f"]);
        }

        /// Only what's sure to conflict is called conflicting: not a rename git may follow, nor a listing GitHub cut.
        #[tokio::test]
        async fn what_can_t_be_told_for_sure_is_taken_to_merge() {
            let renamed = Fake {
                status: "diverged",
                ours: vec![file("f", "renamed", "o1")],
                theirs: vec![file("f", "modified", "t1")],
                ..Fake::default()
            };
            assert!(conflicts("o/renamed", renamed).await.2.is_empty());

            let many = Fake {
                status: "diverged",
                ours: (0..300)
                    .map(|i| file(&format!("f{i}"), "removed", "o"))
                    .collect(),
                theirs: (0..300)
                    .map(|i| file(&format!("f{i}"), "modified", "t"))
                    .collect(),
                ..Fake::default()
            };
            assert!(conflicts("o/many", many).await.2.is_empty());
        }

        #[tokio::test]
        async fn a_pair_of_commits_is_worked_out_once() {
            let same = both_change(b"one\n2\n3\n4\n5\n6\n7\n8\n", b"uno\n2\n3\n4\n5\n6\n7\n8\n");
            let (fake, app, found) = conflicts("o/once", same).await;
            assert_eq!(found, ["f"]);
            assert_eq!(app.conflicts("o/once", "main", "h1").await.unwrap(), ["f"]);
            assert_eq!(fake.compares.load(Ordering::SeqCst), 2);
        }
    }
}
