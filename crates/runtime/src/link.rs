//! The supervisor link (ADR 17): session pods connect outward, authenticate with their projected
//! ServiceAccount token, receive their launch spec and bridge the agent's ACP stdio.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures::{SinkExt, StreamExt};
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, PostParams};
use serde_json::{Value, json};
use sloppod_contracts::capability;
use sloppod_contracts::{AgentContext, InferenceContext, MemoryContext};
use sloppod_protocol::api::SessionKind;
use sloppod_protocol::link::{
    AgentReady, Endpoint, FromSupervisor, GitIdentities, GitIdentity, Launch, Repo, RepoIdentity,
    RunningAgent, ToSupervisor, TranscriptFile, TranscriptRef,
};
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;
use uuid::Uuid;

use crate::adapter::{self, PLACEHOLDER};
use crate::placement::WORKDIR;
use crate::pods::SESSION_LABEL;
use crate::session::Hub;
use crate::{AppState, db};

pub const REPO_DIR: &str = "/workspace/repo";
/// Where sessions without a repository work.
pub const WORK_DIR: &str = "/workspace/work";

/// Where other repositories the session was given are cloned.
pub const REPOS_DIR: &str = "/workspace/repos";

fn work_dir(session: &db::SessionRow) -> &'static str {
    if session.repo.is_some() {
        REPO_DIR
    } else {
        WORK_DIR
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

const DISCONNECTED: &str = "the session's agent disconnected";

impl RpcError {
    /// The answer to a request whose link closed before the agent answered.
    pub fn disconnected() -> Self {
        Self::new(-32002, DISCONNECTED)
    }

    /// Whether this is the answer to a request whose link closed before the agent answered.
    pub fn is_disconnected(&self) -> bool {
        self.code == -32002 && self.message == DISCONNECTED
    }

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn from_value(value: &Value) -> Self {
        Self {
            code: value["code"].as_i64().unwrap_or(-32603),
            message: value["message"].as_str().unwrap_or("error").to_owned(),
            data: value.get("data").cloned(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// JSON-RPC to the agent, carried over the supervisor link.
pub struct AgentConn {
    tx: mpsc::UnboundedSender<ToSupervisor>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcError>>>>,
    next_id: AtomicI64,
    /// Commands run in the pod (`ToSupervisor::Run`) waiting for their result.
    runs: Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>>,
    next_run: std::sync::atomic::AtomicU64,
    closed: std::sync::atomic::AtomicBool,
    /// The supervisor restarts the agent when asked; older ones don't.
    restarts: std::sync::atomic::AtomicBool,
    /// The MCP servers of the session's grants the agent's session was started with, by name, once known.
    servers: Mutex<Option<Vec<String>>>,
    /// Those of them that didn't answer when it started, so it runs without them.
    missing: Mutex<Vec<String>>,
    /// Endpoints the agent was started without, as they didn't answer, answer now.
    late: std::sync::atomic::AtomicBool,
    /// The supervisor writes who commits are by into git's config, and rewrites it when told; older ones don't.
    git_identities: std::sync::atomic::AtomicBool,
}

impl AgentConn {
    pub(crate) fn new(tx: mpsc::UnboundedSender<ToSupervisor>) -> Self {
        Self {
            tx,
            pending: Mutex::default(),
            next_id: AtomicI64::new(1),
            runs: Mutex::default(),
            next_run: std::sync::atomic::AtomicU64::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
            restarts: std::sync::atomic::AtomicBool::new(false),
            servers: Mutex::default(),
            missing: Mutex::default(),
            late: std::sync::atomic::AtomicBool::new(false),
            git_identities: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn send_acp(&self, message: Value) {
        let _ = self.tx.send(ToSupervisor::Acp { message });
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.send_request(method, params).1.await
    }

    /// Sends a request and returns its id, which a supervisor reports while it's open, with its answer to come.
    pub fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> (i64, impl Future<Output = Result<Value, RpcError>> + use<>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        self.send_acp(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let answer = async move { rx.await.unwrap_or_else(|_| Err(RpcError::disconnected())) };
        (id, answer)
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send_acp(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn respond(&self, id: Value, result: Result<Value, RpcError>) {
        let message = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        self.send_acp(message);
    }

    pub fn sync_transcript(&self) {
        let _ = self.tx.send(ToSupervisor::SyncTranscript);
    }

    fn resync_transcript(&self, name: String) {
        let _ = self.tx.send(ToSupervisor::ResyncTranscript { name });
    }

    /// Takes over a request an earlier link sent the agent, so its answer still reaches someone.
    pub(crate) fn adopt(&self, id: i64) -> oneshot::Receiver<Result<Value, RpcError>> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        self.next_id.fetch_max(id + 1, Ordering::Relaxed);
        rx
    }

    /// Tells the supervisor the agent's session is up, so it can report the agent if the link drops.
    pub fn ready(&self, ready: AgentReady) {
        self.started_as(&ready);
        let _ = self.tx.send(ToSupervisor::AgentReady(ready));
    }

    pub(crate) fn allow_restart(&self) {
        self.restarts.store(true, Ordering::Relaxed);
    }

    /// Notes the MCP servers the agent's session was started with, as its supervisor last heard them.
    pub(crate) fn started_with(&self, servers: Option<Vec<String>>) {
        *self.servers.lock().expect("servers lock") = servers;
    }

    /// Notes what the agent's session was started with, as its supervisor keeps it.
    pub(crate) fn started_as(&self, ready: &AgentReady) {
        self.started_with(ready.mcp_servers.clone());
        self.started_without(ready.missing.clone());
    }

    /// The endpoints the agent was started without.
    pub(crate) fn missing(&self) -> Vec<String> {
        self.missing.lock().expect("missing lock").clone()
    }

    /// Notes the endpoints the agent was started without, as they didn't answer in time.
    pub(crate) fn started_without(&self, missing: Vec<String>) {
        *self.missing.lock().expect("missing lock") = missing;
    }

    /// Of `servers`, those the agent has (its session was started with them, and they answered then) and those it was
    /// started with that didn't answer. The rest it wasn't started with at all.
    pub fn reaches(&self, servers: &[String]) -> (Vec<String>, Vec<String>) {
        let started = self.servers.lock().expect("servers lock");
        let missing = self.missing.lock().expect("missing lock");
        servers
            .iter()
            .filter(|name| {
                started
                    .as_deref()
                    .is_some_and(|started| started.contains(name))
            })
            .cloned()
            .partition(|name| !missing.contains(name))
    }

    pub(crate) fn endpoints_up(&self) {
        self.late.store(true, Ordering::Relaxed);
    }

    /// Whether the agent ought to start again to have what it would be given now (#323): the session's grants serve
    /// it other MCP servers than `servers`, or endpoints it started without answer now. Never for a supervisor that
    /// can't restart it, nor for servers not known (an older supervisor's agent).
    pub fn restart_due(&self, servers: &[String]) -> bool {
        if !self.restarts.load(Ordering::Relaxed) {
            return false;
        }
        self.late.load(Ordering::Relaxed)
            || self
                .servers
                .lock()
                .expect("servers lock")
                .as_deref()
                .is_some_and(|started| started != servers)
    }

    /// Asks the supervisor for the state of the session's checkouts now (ADR 25).
    pub(crate) fn report_checkouts(&self) {
        let _ = self.tx.send(ToSupervisor::ReportCheckouts);
    }

    /// Which of `servers` the agent's session wasn't started with, so a restart brings them; none while its servers
    /// aren't known (an older supervisor's agent).
    pub fn new_servers(&self, servers: &[String]) -> Vec<String> {
        let started = self.servers.lock().expect("servers lock");
        let Some(started) = started.as_deref() else {
            return Vec::new();
        };
        servers
            .iter()
            .filter(|name| !started.contains(name))
            .cloned()
            .collect()
    }

    pub(crate) fn allow_git_identities(&self) {
        self.git_identities.store(true, Ordering::Relaxed);
    }

    /// Whether the supervisor takes who commits are by as git config (`Launch::git_identities`).
    pub(crate) fn takes_git_identities(&self) -> bool {
        self.git_identities.load(Ordering::Relaxed)
    }

    /// Tells the supervisor who commits are by now, if it takes that.
    pub(crate) fn set_git_identities(&self, identities: GitIdentities) {
        if self.takes_git_identities() {
            let _ = self.tx.send(ToSupervisor::GitIdentities(identities));
        }
    }

    /// Asks the supervisor to stop the agent and end the link, so the next link launches it afresh.
    pub(crate) fn restart(&self) {
        let _ = self.tx.send(ToSupervisor::Restart);
    }

    pub(crate) fn handle_response(&self, message: &Value) {
        let Some(id) = message["id"].as_i64() else {
            return;
        };
        let Some(tx) = self.pending.lock().expect("pending lock").remove(&id) else {
            return;
        };
        let result = match message.get("error") {
            Some(error) => Err(RpcError::from_value(error)),
            None => Ok(message["result"].clone()),
        };
        let _ = tx.send(result);
    }

    /// Runs a command in the pod, apart from the agent; its output, or why it failed.
    pub async fn run(
        &self,
        command: Vec<String>,
        env: Vec<(String, String)>,
        input: String,
        timeout: Duration,
    ) -> Result<String, String> {
        const GONE: &str = "the session's pod disconnected";
        let id = self.next_run.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            // Under the lock `close` clears runs with, so a run is either refused here or failed there.
            let mut runs = self.runs.lock().expect("runs lock");
            if self.is_closed() {
                return Err(GONE.to_owned());
            }
            runs.insert(id, tx);
        }
        let sent = self.tx.send(ToSupervisor::Run {
            id,
            command,
            env,
            input,
            timeout_secs: timeout.as_secs(),
        });
        if sent.is_err() {
            self.runs.lock().expect("runs lock").remove(&id);
            return Err(GONE.to_owned());
        }
        rx.await.unwrap_or_else(|_| Err(GONE.to_owned()))
    }

    pub(crate) fn run_result(&self, id: u64, output: Option<String>, error: Option<String>) {
        if let Some(tx) = self.runs.lock().expect("runs lock").remove(&id) {
            let _ = tx.send(output.ok_or_else(|| error.unwrap_or_default()));
        }
    }

    /// Whether the link this connection was on has gone.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Fails every outstanding request and run; the link is gone.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending.lock().expect("pending lock").clear();
        let mut runs = self.runs.lock().expect("runs lock");
        runs.clear();
    }
}

/// The session of the pod whose token a request carries, or the response refusing it.
async fn calling_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Uuid, (StatusCode, String)> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(token) = token else {
        return Err((StatusCode::UNAUTHORIZED, "missing bearer token".to_owned()));
    };
    authenticate(state, token).await.map_err(|e| {
        tracing::warn!(error = %e, "supervisor authentication failed");
        (StatusCode::FORBIDDEN, e.to_string())
    })
}

pub async fn handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let session = match calling_session(&state, &headers).await {
        Ok(session) => session,
        Err(refused) => return refused.into_response(),
    };
    // A transcript sync is one message, whole and base64-encoded; axum's default 16 MiB frame limit silently broke
    // the link once a session's transcript passed about 12 MB.
    ws.max_message_size(256 << 20)
        .max_frame_size(256 << 20)
        .on_upgrade(move |socket| run(state, session, socket))
}

/// The session whose pod a ServiceAccount token was issued to, checked by the Kubernetes API.
pub(crate) async fn authenticate(state: &AppState, token: &str) -> anyhow::Result<Uuid> {
    let review = TokenReview {
        spec: TokenReviewSpec {
            token: Some(token.to_owned()),
            audiences: Some(vec!["sloppod".into()]),
        },
        ..Default::default()
    };
    let review = Api::<TokenReview>::all(state.kube.clone())
        .create(&PostParams::default(), &review)
        .await?;
    let status = review.status.context("token review without status")?;
    if status.authenticated != Some(true) {
        bail!(
            "token not authenticated: {}",
            status.error.unwrap_or_default()
        );
    }
    let user = status.user.context("token review without user")?;
    let expected = format!(
        "system:serviceaccount:{}:{}",
        state.config.namespace, state.config.session_service_account
    );
    if user.username.as_deref() != Some(expected.as_str()) {
        bail!("unexpected identity {:?}", user.username);
    }
    let pod = user
        .extra
        .as_ref()
        .and_then(|e| e.get("authentication.kubernetes.io/pod-name"))
        .and_then(|v| v.first())
        .context("token is not bound to a pod")?;
    if let Some(session) = state.pods.session_for_pod(pod) {
        return Ok(session);
    }
    let pod = Api::<Pod>::namespaced(state.kube.clone(), &state.config.namespace)
        .get(pod)
        .await?;
    pod.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(SESSION_LABEL))
        .and_then(|s| s.parse().ok())
        .context("pod is not a session pod")
}

/// How much of a transcript file the runtime reads at once while sending it.
const TRANSCRIPT_CHUNK: i64 = 1 << 20;

/// Sends a pod one of its session's transcript files, a chunk at a time, so a long session's transcript is never
/// all in memory here.
pub async fn transcript(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let session = match calling_session(&state, &headers).await {
        Ok(session) => session,
        Err(refused) => return refused.into_response(),
    };
    if !sloppod_protocol::link::is_transcript_file_name(&name) {
        return (StatusCode::BAD_REQUEST, "not a transcript file name").into_response();
    }
    let len = match db::transcript_len(&state.db, session, &name).await {
        Ok(Some(len)) => len,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let chunks = futures::stream::try_unfold(0, move |offset| {
        let (state, name) = (state.clone(), name.clone());
        async move {
            if offset >= len {
                return Ok(None);
            }
            let chunk =
                db::transcript_chunk(&state.db, session, &name, offset, TRANSCRIPT_CHUNK).await?;
            if chunk.is_empty() {
                return Ok(None);
            }
            let next = offset + chunk.len() as i64;
            Ok::<_, sqlx::Error>(Some((bytes::Bytes::from(chunk), next)))
        }
    });
    (
        [(axum::http::header::CONTENT_LENGTH, len.to_string())],
        Body::from_stream(chunks),
    )
        .into_response()
}

/// Who the session's commits are by (ADR 29): whoever it acts as on each repository. That's the owner's GitHub App,
/// but on a repository its grant has it act on with one of the owner's GitHub tokens, the token's user. An identity
/// that can't be read leaves that repository's commits to the App's.
pub async fn git_identities(state: &AppState, session: &db::SessionRow) -> GitIdentities {
    identities_for(
        &state.credentials,
        &session.owner,
        session.id,
        &session.context().grants,
    )
    .await
}

async fn identities_for(
    credentials: &crate::credentials::Credentials,
    owner: &str,
    session: Uuid,
    grants: &[sloppod_contracts::Grant],
) -> GitIdentities {
    let default = git_identity(credentials, owner).await;
    let mut repos = Vec::new();
    for grant in grants {
        if grant.capability != capability::REPO {
            continue;
        }
        let (Some(repo), Some(credential)) = (grant.param("repo"), grant.param("credential"))
        else {
            continue;
        };
        let identity = match credentials.github_as(owner, Some(credential)).await {
            Ok(user) => {
                user.identity()
                    .instrument(crate::github::acting_span(
                        &session.to_string(),
                        Some(credential),
                    ))
                    .await
            }
            Err(e) => Err(e),
        };
        match identity {
            Ok(identity) => repos.push(RepoIdentity {
                repo: repo.to_owned(),
                identity,
            }),
            Err(e) => {
                tracing::warn!(%session, %repo, error = %e, "no git identity from the GitHub token")
            }
        }
    }
    GitIdentities { default, repos }
}

/// Tells a session's supervisor who its commits are by now, e.g. after its grants changed.
pub async fn refresh_git_identities(state: &AppState, id: Uuid) {
    let Some(agent) = state.hub.agent(id).await else {
        return;
    };
    if !agent.takes_git_identities() {
        return;
    }
    match db::get_session(&state.db, id).await {
        Ok(Some(session)) => agent.set_git_identities(git_identities(state, &session).await),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a session for its git identities")
        }
    }
}

/// Commits are by whoever pushes them: the owner's GitHub App.
async fn git_identity(credentials: &crate::credentials::Credentials, owner: &str) -> GitIdentity {
    let identity = match credentials.github(owner).await {
        Ok(app) => app.identity().await,
        Err(e) => Err(e),
    };
    identity.unwrap_or_else(|e| {
        tracing::warn!(%owner, error = %e, "no git identity from a GitHub App");
        GitIdentity {
            name: "sloppod".to_owned(),
            email: "sloppod@localhost".to_owned(),
        }
    })
}

async fn launch_for(
    state: &AppState,
    session: &db::SessionRow,
    context: &AgentContext,
    fetch_transcript: bool,
    takes_git_identities: bool,
) -> anyhow::Result<(Launch, sloppod_contracts::AgentLaunch)> {
    let adapter = state
        .agents
        .get(&session.agent)
        .with_context(|| format!("no agent called {}", session.agent))?;
    let agent = adapter.launch(context);
    let skills = crate::skills::for_launch(
        &state.db,
        adapter.as_ref(),
        &session.owner,
        session.kind,
        session.id,
    )
    .await;
    let (transcript, transcript_files) = if fetch_transcript {
        let files = db::transcript_lens(&state.db, session.id)
            .await?
            .into_iter()
            .map(|(name, len)| TranscriptRef {
                name,
                len: len as u64,
            })
            .collect();
        (Vec::new(), files)
    } else {
        let files = db::transcripts(&state.db, session.id)
            .await?
            .into_iter()
            .map(|(name, content)| TranscriptFile {
                name,
                content_b64: base64::engine::general_purpose::STANDARD.encode(content),
            })
            .collect();
        (files, Vec::new())
    };
    let mut env = agent.env.clone();
    env.extend([
        ("GH_TOKEN".to_owned(), PLACEHOLDER.to_owned()),
        ("GITHUB_TOKEN".to_owned(), PLACEHOLDER.to_owned()),
    ]);
    // In the environment, an identity would override the config's, so it goes there only for a supervisor that
    // doesn't write the config.
    let git_identities = if takes_git_identities {
        Some(git_identities(state, session).await)
    } else {
        let identity = git_identity(&state.credentials, &session.owner).await;
        env.extend([
            ("GIT_AUTHOR_NAME".to_owned(), identity.name.clone()),
            ("GIT_AUTHOR_EMAIL".to_owned(), identity.email.clone()),
            ("GIT_COMMITTER_NAME".to_owned(), identity.name),
            ("GIT_COMMITTER_EMAIL".to_owned(), identity.email),
        ]);
        None
    };
    // The owner's clock for the agent and its commands, and so for the date Claude Code puts in its prompt (#253).
    match db::user_zone(&state.db, &session.owner).await {
        Ok(zone) => env.push(("TZ".to_owned(), zone.name().to_owned())),
        Err(e) => tracing::warn!(session = %session.id, error = %e, "reading the owner's timezone"),
    }
    let launch = Launch {
        session_id: session.id,
        files: agent
            .files
            .iter()
            .map(|f| sloppod_protocol::link::File {
                path: f.path.clone(),
                content: f.content.clone(),
                overwrite: f.overwrite,
            })
            .collect(),
        transcript_dir: agent.transcript_dir.clone(),
        transcript,
        transcript_files,
        ca_pem: Some(state.ca.cert_pem.clone()),
        repo: session
            .repo
            .as_deref()
            .and_then(|repo| {
                context
                    .session
                    .writable_repo_for(repo)
                    .or_else(|| context.session.readable_repo_for(repo))
            })
            .map(|grant| Repo {
                clone_url: format!("https://github.com/{}.git", grant.repo),
                branch: grant.branch.to_owned(),
                path: REPO_DIR.to_owned(),
                commit: context
                    .session
                    .grants
                    .iter()
                    .find(|g| {
                        g.capability == capability::REPO
                            && g.param("repo")
                                .is_some_and(|r| sloppod_contracts::same_repo(r, grant.repo))
                    })
                    .and_then(|g| g.param("commit"))
                    .map(str::to_owned),
                from: context
                    .session
                    .grants
                    .iter()
                    .find(|g| {
                        g.capability == capability::REPO
                            && g.param("repo")
                                .is_some_and(|r| sloppod_contracts::same_repo(r, grant.repo))
                    })
                    .and_then(|g| g.param("from"))
                    .map(str::to_owned),
            }),
        install_tools: session.repo.is_some(),
        // Until the agent has come up once on the copy (#478): after that it's the session's own workspace.
        workspace_copied: session.workspace_copied_from.is_some(),
        command: agent.command.clone(),
        env,
        cwd: work_dir(session).to_owned(),
        runtime_build: state.config.build.clone(),
        wait_for: wait_for(context),
        skills,
        git_identities,
    };
    Ok((launch, agent))
}

/// What the agent connects to as it starts, and wouldn't try again if it were down then: the MCP servers of the
/// session's grants, and its memory.
fn wait_for(context: &AgentContext) -> Vec<Endpoint> {
    let mut endpoints: Vec<Endpoint> =
        crate::definitions::servers(&context.session.grants, &context.endpoints)
            .into_iter()
            .map(|(name, url)| Endpoint { name, url })
            .collect();
    if let Some(memory) = &context.memory {
        endpoints.push(Endpoint {
            name: "memory".to_owned(),
            url: memory.base_url.clone(),
        });
    }
    endpoints
}

/// The agent's view of its session. With `local_proxy`, its supervisor serves the runtime's endpoints on localhost
/// and attaches the pod's identity; an older supervisor's agent calls the runtime directly.
pub async fn agent_context(
    state: &AppState,
    session: &db::SessionRow,
    local_proxy: bool,
) -> AgentContext {
    let endpoints = if local_proxy {
        format!("http://{}", sloppod_protocol::link::LOCAL_PROXY)
    } else {
        state.config.runtime_url()
    };
    let inference = match session
        .model
        .as_deref()
        .and_then(crate::endpoint::EndpointModel::parse)
    {
        Some(model) => Some(InferenceContext {
            base_url: format!("{endpoints}{}", crate::endpoint::PREFIX),
            context_window: state
                .providers
                .context_window(&session.owner, session.model.as_deref().unwrap_or_default())
                .await,
            model: model.model,
        }),
        None => None,
    };
    let context = session.context();
    let work = crate::work::agent::prompt(&state.db, &context).await;
    let work_items: Vec<_> = crate::work::agent::linked(&state.db, &context)
        .await
        .into_iter()
        .map(|(id, ..)| id)
        .collect();
    let telemetry = crate::telemetry::context(
        &state.config.otlp,
        session,
        &work_items,
        &state.texts,
        &endpoints,
    );
    let namespace = crate::capabilities::grant_with(&context, &crate::capabilities::Part::Memory)
        .and_then(|g| g.param("namespace"))
        .map(str::to_owned);
    let memory = match namespace {
        Some(namespace) => match state.credentials.memini(&session.owner).await {
            Ok(Some(_)) => Some(MemoryContext {
                base_url: format!("{endpoints}{}", crate::memory::PREFIX),
                namespace,
            }),
            _ => None,
        },
        None => None,
    };
    AgentContext {
        session: context,
        workdir: WORKDIR.to_owned(),
        repo: session.repo.clone(),
        repo_dir: work_dir(session).to_owned(),
        repos_dir: REPOS_DIR.to_owned(),
        tools_url: format!("{endpoints}/mcp"),
        endpoints: endpoints.clone(),
        // A review session's instructions are the reviewer's own, not the ones the owner's sessions work by.
        instructions: match session.kind {
            SessionKind::Review => Some(crate::reviews::INSTRUCTIONS.to_owned()),
            SessionKind::Work => db::user_instructions(&state.db, &session.owner)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(session = %session.id, error = %e, "reading the owner's instructions");
                    None
                }),
            SessionKind::Utility => None,
        },
        model: session.model.clone(),
        inference,
        work,
        memory,
        telemetry,
    }
}

async fn run(state: AppState, session_id: Uuid, socket: WebSocket) {
    let Ok(Some(session)) = db::get_session(&state.db, session_id).await else {
        tracing::warn!(session = %session_id, "link from unknown session");
        return;
    };
    // A parked session's pod may still reach out while it shuts down.
    if matches!(
        session.phase(),
        sloppod_protocol::api::Phase::Stopped | sloppod_protocol::api::Phase::Parked
    ) {
        return;
    }
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ToSupervisor>();
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(Duration::from_secs(20));
        loop {
            tokio::select! {
                message = rx.recv() => {
                    let Some(message) = message else { break };
                    let Ok(text) = serde_json::to_string(&message) else { continue };
                    if sink.send(Message::Text(text.into())).await.is_err() { break; }
                }
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                }
            }
        }
    });
    let Some((version, running, local_proxy, fetch_transcript, restart, takes_identities)) =
        hello(&mut stream).await
    else {
        tracing::warn!(session = %session_id, "supervisor connected without a hello");
        writer.abort();
        return;
    };
    tracing::info!(session = %session_id, %version, attach = running.is_some(), "supervisor connected");
    // A pod is running: whatever it does from here, a report taken before it was the workspace as it was left
    // can't say (ADR 25). Here as well as on placing, for a pod the cluster replaced by itself.
    if let Err(e) = db::unfinal_checkouts(&state.db, session_id).await {
        tracing::warn!(session = %session_id, error = %e, "noting the session's workspace is in use again");
    }
    let agent = Arc::new(AgentConn::new(tx.clone()));
    if restart {
        agent.allow_restart();
    }
    if takes_identities {
        agent.allow_git_identities();
    }
    state.hub.attach_agent(session_id, agent.clone()).await;
    let restart_notice = state.hub.take_restart_notice(session_id).await;

    let agent_launch = match running {
        Some(running) => {
            let _ = tx.send(ToSupervisor::Attach {
                runtime_build: state.config.build.clone(),
            });
            agent.started_as(&running.ready);
            state.hub.adopt_agent(session_id, &agent, running).await;
            // The grants may have changed while the link was down.
            if agent.takes_git_identities() {
                let (state, agent, session) = (state.clone(), agent.clone(), session.clone());
                tokio::spawn(async move {
                    agent.set_git_identities(git_identities(&state, &session).await);
                });
            }
            None
        }
        None => {
            state
                .hub
                .set_phase(session_id, sloppod_protocol::api::Phase::Starting)
                .await;
            if let Some(notice) = restart_notice {
                state.hub.notify(session_id, notice).await;
            }
            let context = agent_context(&state, &session, local_proxy).await;
            match launch_for(
                &state,
                &session,
                &context,
                fetch_transcript,
                agent.takes_git_identities(),
            )
            .await
            {
                Ok((launch, agent_launch)) => {
                    let _ = tx.send(ToSupervisor::Launch(Box::new(launch)));
                    let servers = crate::definitions::server_names(&context.session.grants);
                    Some((agent_launch, servers))
                }
                Err(e) => {
                    tracing::error!(session = %session_id, error = %e, "building launch spec");
                    agent_failed(
                        &state,
                        session_id,
                        "The agent couldn't be launched",
                        &format!("{e:#}"),
                    )
                    .await;
                    state.hub.detach_agent(session_id, &agent).await;
                    writer.abort();
                    return;
                }
            }
        }
    };

    // Transcript replacements being put together on this link: file name -> its whole length.
    let mut staging = HashMap::new();
    let resyncs = PendingResyncs::default();
    // An agent that couldn't start its session ends the link, so the supervisor starts it again after a pause.
    let (start_failed, mut start_failures) = mpsc::unbounded_channel::<()>();
    loop {
        let next = tokio::select! {
            next = tokio::time::timeout(LINK_TIMEOUT, stream.next()) => next,
            _ = start_failures.recv() => break,
        };
        let message = match next {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(e))) => {
                tracing::warn!(session = %session_id, error = %e, "the supervisor link failed");
                break;
            }
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(session = %session_id, "no word from the supervisor; dropping the link");
                break;
            }
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => break,
            _ => continue,
        };
        let message: FromSupervisor = match serde_json::from_str(&text) {
            Ok(message) => message,
            Err(e) => {
                tracing::warn!(session = %session_id, error = %e, "bad supervisor message");
                continue;
            }
        };
        match message {
            FromSupervisor::Hello { .. } => {}
            FromSupervisor::Status { message } => {
                tracing::info!(session = %session_id, %message, "supervisor status");
                match db::set_agent_status(&state.db, session_id, &message).await {
                    Ok(()) => state.hub.broadcast_session(session_id).await,
                    Err(e) => {
                        tracing::warn!(session = %session_id, error = %e, "storing the agent's status")
                    }
                }
            }
            FromSupervisor::AgentStarted { missing } => {
                agent.started_without(missing);
                let Some((agent_launch, servers)) = agent_launch.clone() else {
                    continue;
                };
                let (state, agent, session) = (state.clone(), agent.clone(), session.clone());
                let start_failed = start_failed.clone();
                tokio::spawn(async move {
                    if let Err(e) =
                        start_agent_session(&state, &agent, &session, &agent_launch, servers).await
                    {
                        tracing::error!(session = %session.id, error = %e, "starting agent session");
                        // A link that went down took the startup's requests with it; that isn't the agent failing.
                        if !agent.is_closed() {
                            agent_failed(
                                &state,
                                session.id,
                                "The agent couldn't start",
                                &format!("{e:#}"),
                            )
                            .await;
                            let _ = start_failed.send(());
                        }
                    }
                });
            }
            FromSupervisor::Acp { message } => {
                from_agent(&state.hub, session_id, &agent, message).await
            }
            FromSupervisor::Transcript { files } => {
                for file in files
                    .into_iter()
                    .filter(|f| transcript_name_ok(session_id, &f.name))
                {
                    let Ok(content) =
                        base64::engine::general_purpose::STANDARD.decode(&file.content_b64)
                    else {
                        continue;
                    };
                    if let Err(e) =
                        db::upsert_transcript(&state.db, session_id, &file.name, &content).await
                    {
                        tracing::error!(session = %session_id, error = %e, "storing transcript");
                    }
                }
            }
            FromSupervisor::TranscriptAppend {
                name,
                offset,
                content_b64,
                replaces,
            } if transcript_name_ok(session_id, &name) => {
                let Ok(content) = base64::engine::general_purpose::STANDARD.decode(&content_b64)
                else {
                    tracing::warn!(session = %session_id, file = %name, "undecodable transcript sync");
                    continue;
                };
                let stored = store_transcript_piece(
                    &state.db,
                    session_id,
                    &mut staging,
                    &name,
                    offset,
                    &content,
                    replaces,
                )
                .await;
                if let Err(e) = &stored {
                    tracing::error!(session = %session_id, file = %name, offset, error = %e, "storing transcript; asking for all of it again shortly");
                    // Whatever was staged may be missing a piece too; the whole file comes again.
                    staging.remove(&name);
                }
                match resync_after(&stored) {
                    None => {}
                    // A retry that's pending asks for all of it anyway.
                    Some(Duration::ZERO) if resyncs.pending(&name) => {}
                    Some(Duration::ZERO) => {
                        tracing::warn!(session = %session_id, file = %name, offset, "transcript out of step; asking for all of it");
                        agent.resync_transcript(name);
                    }
                    // One retry per file at a time: the other pieces of a transfer that fails all along wait for it
                    // rather than each asking for the whole file again.
                    Some(delay) if resyncs.schedule(&name) => {
                        let (agent, resyncs) = (agent.clone(), resyncs.clone());
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            resyncs.fired(&name);
                            agent.resync_transcript(name);
                        });
                    }
                    Some(_) => {}
                }
            }
            // Its name was refused above.
            FromSupervisor::TranscriptAppend { .. } => {}
            FromSupervisor::AgentExited { code } => {
                tracing::warn!(session = %session_id, ?code, "agent exited");
                if code != Some(0) {
                    let how =
                        code.map_or("was killed".to_owned(), |c| format!("exited with code {c}"));
                    agent_failed(
                        &state,
                        session_id,
                        "The agent stopped",
                        &format!("The agent {how}; it's started again."),
                    )
                    .await;
                    state.events.emit(
                        session_id,
                        crate::events::restarted("agent", "agent_exited"),
                    );
                }
            }
            FromSupervisor::Error { message } => {
                tracing::error!(session = %session_id, %message, "supervisor error");
                agent_failed(
                    &state,
                    session_id,
                    "The session's pod couldn't start the agent",
                    &message,
                )
                .await;
            }
            FromSupervisor::Commands { running, lines } => {
                state
                    .hub
                    .set_commands(session_id, &agent, running, lines)
                    .await;
            }
            FromSupervisor::Checkouts {
                checkouts,
                requested,
                complete,
                taken_at,
                last,
            } => {
                let state = state.clone();
                let report = crate::checkouts::Report {
                    checkouts,
                    requested,
                    complete,
                    taken_at,
                    last,
                };
                tokio::spawn(async move {
                    crate::checkouts::on_report(&state, session_id, report).await
                });
            }
            FromSupervisor::Disk { used, size } => {
                let report = keep_disk(&state.db, &state.hub, session_id, used, size).await;
                // Filling up: its volume grows, or it's told once that it can't (#479). In the background: it asks
                // the cluster, and tells the session, without holding up the messages that follow.
                tokio::spawn(crate::storage::on_disk(
                    state.placement.clone(),
                    state.db.clone(),
                    state.hub.clone(),
                    state.events.clone(),
                    crate::storage::Growth::settings(&state.config),
                    session_id,
                    report,
                ));
            }
            FromSupervisor::RunResult { id, output, error } => {
                agent.run_result(id, output, error);
            }
            FromSupervisor::EndpointsUp => {
                tracing::info!(session = %session_id, "endpoints the agent started without answer now");
                agent.endpoints_up();
                let state = state.clone();
                tokio::spawn(
                    async move { crate::lifecycle::restart_if_due(&state, session_id).await },
                );
            }
            FromSupervisor::ShutdownReport { running } => {
                tracing::info!(session = %session_id, commands = running.len(), "pod stopping with commands running");
                // This agent is about to be stopped with its pod, so a notice waits for the next one.
                state.hub.retire_agent(session_id, &agent).await;
                state
                    .hub
                    .commands_ended(session_id, shutdown_notice(&running))
                    .await;
            }
        }
    }
    tracing::info!(session = %session_id, "supervisor disconnected");
    agent.close();
    state.hub.detach_agent(session_id, &agent).await;
    writer.abort();
}

/// The transcript files a retry is pending for after a storage error, so each has at most one (#350).
#[derive(Clone, Default)]
pub(crate) struct PendingResyncs(Arc<Mutex<std::collections::HashSet<String>>>);

impl PendingResyncs {
    /// Whether to schedule a retry for `name`: not if one is pending already.
    pub(crate) fn schedule(&self, name: &str) -> bool {
        self.0.lock().expect("resyncs lock").insert(name.to_owned())
    }

    pub(crate) fn pending(&self, name: &str) -> bool {
        self.0.lock().expect("resyncs lock").contains(name)
    }

    /// The retry for `name` is being sent: a failure from here on is the new transfer's, and schedules another.
    pub(crate) fn fired(&self, name: &str) {
        self.0.lock().expect("resyncs lock").remove(name);
    }
}

/// How long after a piece that couldn't be stored the whole file is asked for again: long enough for a database that
/// failed for a moment to be back, and to keep a database that stays down from being asked every moment.
const RESYNC_AFTER_ERROR: Duration = Duration::from_secs(5);

/// When to ask the supervisor for the whole of a transcript file again, after storing a piece of it: at once when the
/// piece was out of step with the stored copy, after a while when it couldn't be stored. The supervisor counts a piece
/// as synced once it's sent, so a lost last piece would otherwise never come again (#350).
pub(crate) fn resync_after(stored: &sqlx::Result<bool>) -> Option<Duration> {
    match stored {
        Ok(true) => None,
        Ok(false) => Some(Duration::ZERO),
        Err(_) => Some(RESYNC_AFTER_ERROR),
    }
}

/// Stores a piece of a transcript sync; returns whether it was in step with the stored copy. A replacement that comes
/// in several pieces is staged, so the stored copy stays whole until the last piece is in.
pub(crate) async fn store_transcript_piece(
    db: &sqlx::PgPool,
    session: Uuid,
    staging: &mut HashMap<String, u64>,
    name: &str,
    offset: u64,
    content: &[u8],
    replaces: Option<u64>,
) -> sqlx::Result<bool> {
    let len = content.len() as u64;
    if offset == 0 {
        match replaces {
            Some(total) if total > len => {
                db::upsert_transcript(db, session, &db::staged_transcript(name), content).await?;
                staging.insert(name.to_owned(), total);
            }
            _ => {
                staging.remove(name);
                db::upsert_transcript(db, session, name, content).await?;
            }
        }
        return Ok(true);
    }
    let Some(&total) = staging.get(name) else {
        return db::append_transcript(db, session, name, offset, content).await;
    };
    if !db::append_transcript(db, session, &db::staged_transcript(name), offset, content).await? {
        staging.remove(name);
        return Ok(false);
    }
    if offset + len >= total {
        staging.remove(name);
        db::promote_transcript(db, session, name).await?;
    }
    Ok(true)
}

/// Shows why the agent failed: on the session while it's started again, and in the transcript the first time.
async fn agent_failed(state: &AppState, session: Uuid, title: &str, error: &str) {
    match db::set_agent_error(&state.db, session, error).await {
        Ok(true) => {
            state
                .hub
                .record(
                    session,
                    json!({"sessionUpdate": "notice", "severity": "error", "title": title, "description": error}),
                )
                .await;
            state.hub.broadcast_session(session).await;
        }
        Ok(false) => state.hub.broadcast_session(session).await,
        Err(e) => tracing::warn!(%session, error = %e, "storing the agent's error"),
    }
}

/// Keeps a session's disk report with it (#455) and stamps it (#479): the time is taken first, as the report comes
/// in, before anything is awaited. Keeping it and telling the UIs can be slow — a link that is being replaced, a store
/// that is busy — and a report they hold up mustn't look newer than one that came in after it, or an old report
/// decides over the newer one's word (`Hub::on_disk_report`).
pub(crate) async fn keep_disk(
    db: &sqlx::PgPool,
    hub: &Arc<Hub>,
    id: Uuid,
    used: u64,
    size: u64,
) -> crate::storage::Report {
    let at = std::time::Instant::now();
    // Kept with the session, so a parked one still shows its last known use (#455).
    match db::set_disk(db, id, used, size).await {
        Ok(()) => hub.broadcast_session(id).await,
        Err(e) => tracing::warn!(session = %id, error = %e, "keeping a session's disk use"),
    }
    crate::storage::Report { at, used, size }
}

/// Keeps how full a session's context is, from a `usage_update` its agent sent (`used` and `size`, in tokens, #508), and
/// tells the UIs when that changed. `at` is when it came in, taken before anything waits: the hook is called in the
/// order the updates arrive.
pub(crate) async fn keep_context(
    db: &sqlx::PgPool,
    hub: &Arc<Hub>,
    id: Uuid,
    update: &Value,
    at: chrono::DateTime<chrono::Utc>,
) {
    let (Some(used), Some(size)) = (update["used"].as_u64(), update["size"].as_u64()) else {
        return;
    };
    match db::set_context(db, id, used, size, at).await {
        Ok(true) => hub.broadcast_session(id).await,
        Ok(false) => {}
        Err(e) => tracing::warn!(session = %id, error = %e, "keeping a session's context use"),
    }
}

/// Tells the agent which of its commands its pod's ending cut off.
fn shutdown_notice(running: &[sloppod_protocol::link::RunningProcess]) -> String {
    let mut notice = "sloppod: your session's pod was stopped (to be replaced, parked, or moved) while these of your \
                      commands were still running. They were ended; start again whichever you still need:"
        .to_owned();
    for process in running {
        notice.push_str(&format!("\n- `{}`", process.command));
        if let Some(tail) = &process.output_tail {
            notice.push_str(&format!(", which last wrote:\n```\n{tail}\n```"));
        }
    }
    notice
}

/// A transcript file name the session's pod can be given back; one that isn't is dropped and logged.
fn transcript_name_ok(session: Uuid, name: &str) -> bool {
    let ok = sloppod_protocol::link::is_transcript_file_name(name);
    if !ok {
        tracing::warn!(%session, file = %name, "not storing a transcript file with that name");
    }
    ok
}

async fn start_agent_session(
    state: &AppState,
    agent: &Arc<AgentConn>,
    session: &db::SessionRow,
    launch: &sloppod_contracts::AgentLaunch,
    servers: Vec<String>,
) -> anyhow::Result<()> {
    let init = agent
        .request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": launch.client_capabilities,
                "clientInfo": {"name": "sloppod", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("initialize: {e}"))?;
    state.hub.set_agent_capabilities(init.clone());

    // The session row may have changed since the link opened.
    let session = db::get_session(&state.db, session.id)
        .await?
        .context("session vanished")?;
    let (agent_session_id, response) = match &session.agent_session_id {
        Some(existing) => {
            let mut params = launch.load_session.clone();
            params["sessionId"] = json!(existing);
            params["cwd"] = json!(work_dir(&session));
            state.hub.set_loading(session.id, true).await;
            let response = agent.request("session/load", params).await;
            state.hub.set_loading(session.id, false).await;
            match response {
                Ok(mut response) => {
                    set_mode(agent, &session, launch, existing, &mut response).await;
                    (existing.clone(), response)
                }
                Err(e) => {
                    tracing::warn!(session = %session.id, error = %e, "session/load failed; starting a new agent session");
                    new_agent_session(agent, &session, launch).await?
                }
            }
        }
        None => new_agent_session(agent, &session, launch).await?,
    };
    let mut agent_state = adapter::agent_state(&response);
    // The adapter's name and version, for debug bundles (#378).
    if let Some(info) = init.get("agentInfo") {
        agent_state["agentInfo"] = info.clone();
    }
    db::set_agent_session(&state.db, session.id, &agent_session_id, &agent_state).await?;
    db::clear_agent_status(&state.db, session.id).await?;
    // Its agent is up on a workspace copied from its parent's (#478): the copy has been taken over — the checkout is
    // on this session's own branch and the parent's identity is gone — so a start from here on is the session's own
    // workspace and nothing of it is undone.
    if session.workspace_copied_from.is_some()
        && let Err(e) = db::clear_workspace_copied_from(&state.db, session.id).await
    {
        tracing::warn!(session = %session.id, error = %e, "forgetting a taken-over workspace copy");
    }
    // Cleared once a turn starts with it, so an agent that goes before then leaves it for the next.
    let pending = db::pending_prompt(&state.db, session.id).await?;
    agent.ready(AgentReady {
        agent_session_id: agent_session_id.clone(),
        capabilities: init,
        mcp_servers: Some(servers),
        missing: agent.missing(),
    });
    state
        .hub
        .agent_ready(session.id, agent, agent_session_id, agent_state, pending)
        .await;
    Ok(())
}

async fn new_agent_session(
    agent: &Arc<AgentConn>,
    session: &db::SessionRow,
    launch: &sloppod_contracts::AgentLaunch,
) -> anyhow::Result<(String, Value)> {
    let mut params = launch.new_session.clone();
    params["cwd"] = json!(work_dir(session));
    let mut response = agent
        .request("session/new", params)
        .await
        .map_err(|e| anyhow::anyhow!("session/new: {e}"))?;
    let agent_session_id = response["sessionId"]
        .as_str()
        .context("session/new without sessionId")?
        .to_owned();
    set_mode(agent, session, launch, &agent_session_id, &mut response).await;
    Ok((agent_session_id, response))
}

async fn set_mode(
    agent: &Arc<AgentConn>,
    session: &db::SessionRow,
    launch: &sloppod_contracts::AgentLaunch,
    agent_session_id: &str,
    response: &mut Value,
) {
    let Some(mode) = &launch.mode else {
        return;
    };
    match agent
        .request(
            "session/set_mode",
            json!({"sessionId": agent_session_id, "modeId": mode}),
        )
        .await
    {
        Ok(_) => response["modes"]["currentModeId"] = json!(mode),
        Err(e) => {
            tracing::warn!(session = %session.id, %mode, error = %e, "switching the agent's mode")
        }
    }
}

/// Routes an ACP message from the agent: requests and notifications to the hub, responses to their caller.
pub(crate) async fn from_agent(
    hub: &Arc<Hub>,
    session_id: Uuid,
    agent: &Arc<AgentConn>,
    message: Value,
) {
    if message.get("method").is_some() {
        if message.get("id").is_some() {
            hub.on_agent_request(session_id, agent, message).await;
        } else {
            hub.on_agent_notification(session_id, agent, message).await;
        }
    } else {
        agent.handle_response(&message);
    }
}

/// How long the link may be silent before it counts as dead; the supervisor pings every 20 s.
const LINK_TIMEOUT: Duration = Duration::from_secs(60);

/// The supervisor's first message: its version, and the agent it kept running if there is one.
async fn hello(
    stream: &mut futures::stream::SplitStream<WebSocket>,
) -> Option<(String, Option<RunningAgent>, bool, bool, bool, bool)> {
    loop {
        let message = tokio::time::timeout(LINK_TIMEOUT, stream.next())
            .await
            .ok()??
            .ok()?;
        match message {
            Message::Text(text) => {
                return match serde_json::from_str(&text).ok()? {
                    FromSupervisor::Hello {
                        version,
                        agent,
                        local_proxy,
                        fetch_transcript,
                        restart,
                        git_identities,
                    } => Some((
                        version,
                        agent,
                        local_proxy,
                        fetch_transcript,
                        restart,
                        git_identities,
                    )),
                    _ => None,
                };
            }
            Message::Close(_) => return None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod restart_tests {
    use sloppod_contracts::{Grant, MemoryContext, SessionContext, SessionRole, capability};

    use super::*;

    fn servers(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn an_agent_is_due_a_restart_when_its_servers_changed_or_endpoints_it_lacked_answer() {
        let agent = AgentConn::new(mpsc::unbounded_channel().0);
        agent.started_with(Some(servers(&["docs"])));
        // A supervisor that can't restart it is never asked to.
        assert!(!agent.restart_due(&servers(&["docs", "victorialogs"])));

        agent.allow_restart();
        assert!(!agent.restart_due(&servers(&["docs"])));
        assert!(agent.restart_due(&servers(&["docs", "victorialogs"])));
        assert!(agent.restart_due(&[]));

        // An older supervisor's agent, whose servers aren't known, is left alone.
        agent.started_with(None);
        assert!(!agent.restart_due(&servers(&["docs", "victorialogs"])));

        agent.endpoints_up();
        assert!(agent.restart_due(&[]));
    }

    #[test]
    fn a_restart_brings_the_servers_the_agent_started_without() {
        let agent = AgentConn::new(mpsc::unbounded_channel().0);
        assert!(agent.new_servers(&servers(&["docs"])).is_empty());
        agent.started_with(Some(servers(&["docs", "victorialogs"])));
        assert_eq!(
            agent.new_servers(&servers(&["docs", "grafana"])),
            servers(&["grafana"])
        );
        assert!(agent.new_servers(&servers(&["docs"])).is_empty());
    }

    #[test]
    fn an_agent_reaches_the_servers_it_started_with_that_answered() {
        let agent = AgentConn::new(mpsc::unbounded_channel().0);
        agent.started_with(Some(servers(&["docs", "victorialogs"])));
        agent.started_without(servers(&["victorialogs", "memory"]));
        assert_eq!(
            agent.reaches(&servers(&["docs", "victorialogs", "grafana"])),
            (servers(&["docs"]), servers(&["victorialogs"]))
        );
    }

    #[test]
    fn the_agent_waits_for_its_grants_servers_and_its_memory() {
        let context = AgentContext {
            session: SessionContext {
                session_id: "s".into(),
                owner: "dev".into(),
                grants: vec![
                    Grant::new(capability::DOCS, json!({})),
                    Grant::new(capability::PACKAGES, json!({})),
                    Grant::new("victorialogs", json!({"definition": "d"})),
                ],
                role: SessionRole::Work,
            },
            workdir: WORKDIR.into(),
            repo: None,
            repo_dir: REPO_DIR.into(),
            repos_dir: REPOS_DIR.into(),
            tools_url: "http://127.0.0.1:7777/mcp".into(),
            endpoints: "http://127.0.0.1:7777".into(),
            instructions: None,
            model: None,
            inference: None,
            memory: Some(MemoryContext {
                base_url: "http://127.0.0.1:7777/memini".into(),
                namespace: "dev".into(),
            }),
            work: None,
            telemetry: None,
        };
        let endpoint = |name: &str, url: &str| Endpoint {
            name: name.into(),
            url: url.into(),
        };
        assert_eq!(
            wait_for(&context),
            [
                endpoint("docs", "http://127.0.0.1:7777/servers/docs"),
                endpoint("victorialogs", "http://127.0.0.1:7777/servers/victorialogs"),
                endpoint("memory", "http://127.0.0.1:7777/memini"),
            ]
        );
        assert_eq!(
            crate::definitions::server_names(&context.session.grants),
            ["docs", "victorialogs"]
        );
    }
}

#[cfg(test)]
mod shutdown_tests {
    use sloppod_protocol::link::RunningProcess;

    use super::*;

    #[test]
    fn the_agent_hears_what_its_pod_cut_off() {
        let notice = shutdown_notice(&[
            RunningProcess {
                command: "bash -c cargo test".into(),
                output_tail: Some("test a ... ok".into()),
            },
            RunningProcess {
                command: "bash -c npm run dev".into(),
                output_tail: None,
            },
        ]);
        assert!(notice.starts_with("sloppod: your session's pod was stopped"));
        assert!(
            notice.contains("\n- `bash -c cargo test`, which last wrote:\n```\ntest a ... ok\n```")
        );
        assert!(notice.ends_with("\n- `bash -c npm run dev`"));
    }
}

#[cfg(test)]
mod git_identity_tests {
    use base64::Engine;
    use serde_json::json;
    use sloppod_contracts::{Grant, capability};
    use sloppod_protocol::link::{GitIdentities, GitIdentity, RepoIdentity};
    use uuid::Uuid;

    use crate::credentials::{Credentials, GITHUB_APP, GITHUB_USER};
    use crate::github::GitHubApp;

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn commits_are_by_the_app_but_on_repositories_acted_on_with_a_token(db: sqlx::PgPool) {
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let credentials = Credentials::new(db, crate::vault::Vault::from_base64(&key).unwrap())
            .await
            .unwrap();
        let (_fake, app) = crate::github::tests::fake_github().await;
        let api = app.api().to_owned();
        credentials
            .add_github_client("dev", GITHUB_APP, json!({}), app)
            .await;
        let token = credentials
            .add_github_client(
                "dev",
                GITHUB_USER,
                json!({"login": "ada"}),
                GitHubApp::for_user_with_api(&api, "github_pat_x".into(), "ada".into()).unwrap(),
            )
            .await
            .to_string();
        let repo = |repo: &str, credential: Option<&str>| {
            let mut params = json!({"repo": repo, "access": "rw", "branch": "b"});
            if let Some(credential) = credential {
                params["credential"] = json!(credential);
            }
            Grant::new(capability::REPO, params)
        };
        let grants = [
            repo("o/r", None),
            repo("ada/mine", Some(&token)),
            // A token that's gone leaves the repository to the App.
            repo("ada/gone", Some(&Uuid::new_v4().to_string())),
            Grant::new(capability::GITHUB, json!({})),
        ];
        let identities = super::identities_for(&credentials, "dev", Uuid::new_v4(), &grants).await;
        assert_eq!(
            identities,
            GitIdentities {
                default: GitIdentity {
                    name: "sloppod-test[bot]".into(),
                    email: "3+sloppod-test[bot]@users.noreply.github.com".into(),
                },
                repos: vec![RepoIdentity {
                    repo: "ada/mine".into(),
                    identity: GitIdentity {
                        name: "ada".into(),
                        email: "7+ada@users.noreply.github.com".into(),
                    },
                }],
            }
        );
    }
}
