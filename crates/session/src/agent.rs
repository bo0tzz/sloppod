//! JSON-RPC to the agent over the supervisor link (ADR 17), and routing what the agent sends to the hub.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sloppod_base::api_error::{ApiError, ErrorKind};
use sloppod_protocol::link::{
    AgentReady, GitIdentities, GitIdentity, RepoIdentity, StreamTarget, ToSupervisor,
};
use sloppod_protocol::tool_store::ToolOutcome;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::session::Hub;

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
        Self::of(ErrorKind::Unavailable, DISCONNECTED)
    }

    /// Whether this is the answer to a request whose link closed before the agent answered.
    pub fn is_disconnected(&self) -> bool {
        self.code == ErrorKind::Unavailable.rpc_code() && self.message == DISCONNECTED
    }

    /// An error of sloppod's own, coded as on every surface (`sloppod_base::api_error`).
    pub fn of(kind: ErrorKind, message: impl Into<String>) -> Self {
        ApiError::new(kind, message).into()
    }

    /// The runtime's own failure: logged, and answered without its detail.
    pub fn internal(error: impl Into<ApiError>) -> Self {
        error.into().into()
    }

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn from_value(value: &Value) -> Self {
        Self {
            code: value["code"].as_i64().unwrap_or(-32603),
            message: value["message"].as_str().unwrap_or("error").to_owned(),
            data: value.get("data").cloned(),
        }
    }
}

impl From<ApiError> for RpcError {
    fn from(e: ApiError) -> Self {
        Self {
            code: e.kind.rpc_code(),
            message: e.message,
            data: Some(json!({"code": e.kind.code()})),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// Who commits are by, as sent to the supervisor on one link.
#[derive(Default)]
struct SentIdentities {
    /// Which lookup is the latest: an earlier one that ends later doesn't send what it found.
    lookup: u64,
    /// The default sent last, once one was (at launch or since); within, none for one that names no one.
    default: Option<Option<GitIdentity>>,
}

/// The link's channel to the supervisor, which takes nothing once the supervisor was sent a `Redirect` (ADR 38): the
/// link's writer stops behind it, so what came after would be dropped unsent. Refused here instead, it's handled as on
/// a link that went, and reaches the agent from the session's next owner.
struct Gated {
    tx: mpsc::UnboundedSender<ToSupervisor>,
    redirected: Mutex<bool>,
}

/// The supervisor isn't reached on this link any more: it went, or was redirected.
#[derive(Debug)]
struct Unlinked;

impl Gated {
    fn send(&self, message: ToSupervisor) -> Result<(), Unlinked> {
        let redirected = self.redirected.lock().expect("gate lock");
        if *redirected {
            return Err(Unlinked);
        }
        self.tx.send(message).map_err(|_| Unlinked)
    }

    /// Queues the `Redirect`, under the lock sends take, so each is queued before it or refused.
    fn redirect(&self, address: String) -> bool {
        let mut redirected = self.redirected.lock().expect("gate lock");
        if self.tx.send(ToSupervisor::Redirect { address }).is_err() {
            return false;
        }
        *redirected = true;
        true
    }

    fn redirected(&self) -> bool {
        *self.redirected.lock().expect("gate lock")
    }
}

/// What a command run in the pod fails with once the link has gone.
const GONE: &str = "the session's pod disconnected";

/// Something for the agent refused unsent, because this link was redirected as its replica hands the session off
/// (ADR 38): it's the next owner's to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Redirected;

/// JSON-RPC to the agent, carried over the supervisor link.
pub struct AgentConn {
    tx: Gated,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcError>>>>,
    next_id: AtomicI64,
    /// Commands run in the pod (`ToSupervisor::Run`) waiting for their result.
    runs: Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>>,
    next_run: std::sync::atomic::AtomicU64,
    closed: std::sync::atomic::AtomicBool,
    /// The runtime dropped the link ([`AgentConn::drop_link`]): its handler ends it.
    dropped: tokio::sync::Notify,
    /// The supervisor restarts the agent when asked; older ones don't.
    restarts: std::sync::atomic::AtomicBool,
    /// It also restarts the agent in its turn, looking for the agent's commands first (`RestartInTurn`); older ones don't.
    restarts_in_turn: std::sync::atomic::AtomicBool,
    /// The MCP servers of the session's grants the agent's session was started with, by name, once known.
    servers: Mutex<Option<Vec<String>>>,
    /// Those of them that didn't answer when it started, so it runs without them.
    missing: Mutex<Vec<String>>,
    /// Endpoints the agent was started without, as they didn't answer, answer now.
    late: std::sync::atomic::AtomicBool,
    /// The supervisor writes who commits are by into git's config, and rewrites it when told; older ones don't.
    git_identities: std::sync::atomic::AtomicBool,
    /// It also takes an agent launched without them, and identities without a default (`late_git_identities`).
    late_git_identities: std::sync::atomic::AtomicBool,
    /// Who commits are by, as sent to the supervisor on this link, and which lookup of it is the latest.
    identities: Mutex<SentIdentities>,
    /// The supervisor writes sealed files into checkouts (ADR 36); older ones don't.
    write_files: std::sync::atomic::AtomicBool,
    /// The supervisor opens streams to ports and files (ADR 34); older ones don't.
    streams: std::sync::atomic::AtomicBool,
    /// It also dials them back to the replica the runtime names (`streams_to`, ADR 38); older ones dial back to the
    /// replica their link is on.
    streams_to: std::sync::atomic::AtomicBool,
    /// It also lists directories (`StreamTarget::Listing`, ADR 34 2026-12-22); older ones don't.
    listings: std::sync::atomic::AtomicBool,
    /// The supervisor writes files uploaded to the session; older ones don't.
    uploads: std::sync::atomic::AtomicBool,
    /// Uploaded files sent to the supervisor (`ToSupervisor::Upload`), waiting to hear where they were written.
    writes: Mutex<HashMap<Uuid, oneshot::Sender<Result<String, String>>>>,
    /// The supervisor follows `Redirect` to the replica that owns the session (ADR 38); older ones don't.
    redirects: std::sync::atomic::AtomicBool,
    /// Whether the link's handler has returned ([`LinkOver`]), so it handles nothing more of what the supervisor sent.
    over: std::sync::atomic::AtomicBool,
    /// The supervisor has its agent up (attached, or started), so what it's sent now isn't dropped while it prepares.
    up: std::sync::atomic::AtomicBool,
    /// The supervisor was sent `AgentReady` on this link, or found its agent running ([`AgentConn::set_attachable`]):
    /// one redirected now reconnects with the agent to attach to, rather than starting it over.
    attachable: std::sync::atomic::AtomicBool,
}

impl AgentConn {
    pub fn new(tx: mpsc::UnboundedSender<ToSupervisor>) -> Self {
        Self {
            tx: Gated {
                tx,
                redirected: Mutex::new(false),
            },
            pending: Mutex::default(),
            next_id: AtomicI64::new(1),
            runs: Mutex::default(),
            next_run: std::sync::atomic::AtomicU64::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
            dropped: tokio::sync::Notify::new(),
            restarts: std::sync::atomic::AtomicBool::new(false),
            restarts_in_turn: std::sync::atomic::AtomicBool::new(false),
            servers: Mutex::default(),
            missing: Mutex::default(),
            late: std::sync::atomic::AtomicBool::new(false),
            git_identities: std::sync::atomic::AtomicBool::new(false),
            late_git_identities: std::sync::atomic::AtomicBool::new(false),
            identities: Mutex::default(),
            write_files: std::sync::atomic::AtomicBool::new(false),
            streams: std::sync::atomic::AtomicBool::new(false),
            streams_to: std::sync::atomic::AtomicBool::new(false),
            listings: std::sync::atomic::AtomicBool::new(false),
            uploads: std::sync::atomic::AtomicBool::new(false),
            writes: Mutex::default(),
            up: std::sync::atomic::AtomicBool::new(false),
            attachable: std::sync::atomic::AtomicBool::new(false),
            redirects: std::sync::atomic::AtomicBool::new(false),
            over: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Says whether it was sent: not on a link that went, or once the supervisor was redirected.
    fn send_acp(&self, message: Value) -> bool {
        self.tx.send(ToSupervisor::Acp { message }).is_ok()
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.send_request(method, params).1.await
    }

    /// Sends a request and returns its id, which a supervisor reports while it's open, with its answer to come. One that
    /// can't be sent is answered at once as disconnected.
    pub fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> (i64, impl Future<Output = Result<Value, RpcError>> + use<>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        if !self.send_acp(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})) {
            self.pending.lock().expect("pending lock").remove(&id);
        }
        let answer = async move { rx.await.unwrap_or_else(|_| Err(RpcError::disconnected())) };
        (id, answer)
    }

    /// Says whether it was sent.
    pub fn notify(&self, method: &str, params: Value) -> bool {
        self.send_acp(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Says whether it was sent.
    pub fn respond(&self, id: Value, result: Result<Value, RpcError>) -> bool {
        let message = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        self.send_acp(message)
    }

    pub fn sync_transcript(&self) {
        let _ = self.tx.send(ToSupervisor::SyncTranscript);
    }

    pub fn resync_transcript(&self, name: String) {
        let _ = self.tx.send(ToSupervisor::ResyncTranscript { name });
    }

    /// Answers the supervisor's `InstallTools` (ADR 12).
    pub fn tools_installed(&self, id: Uuid, tools: Vec<ToolOutcome>, error: Option<String>) {
        let _ = self
            .tx
            .send(ToSupervisor::ToolsInstalled { id, tools, error });
    }

    /// Takes over a request an earlier link sent the agent, so its answer still reaches someone.
    pub fn adopt(&self, id: i64) -> oneshot::Receiver<Result<Value, RpcError>> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        self.next_id.fetch_max(id + 1, Ordering::Relaxed);
        rx
    }

    /// Tells the supervisor the agent's session is up, so it can report the agent if the link drops.
    pub fn ready(&self, ready: AgentReady) {
        self.started_as(&ready);
        let _ = self.tx.send(ToSupervisor::AgentReady(ready));
        // After it's queued, so a `Redirect` sent once this holds comes behind it.
        self.set_attachable();
    }

    pub fn allow_restart(&self) {
        self.restarts.store(true, Ordering::Relaxed);
    }

    /// Whether its supervisor restarts the agent when asked (`restart`).
    pub fn restarts(&self) -> bool {
        self.restarts.load(Ordering::Relaxed)
    }

    pub fn allow_restart_in_turn(&self) {
        self.restarts_in_turn.store(true, Ordering::Relaxed);
    }

    /// Whether its supervisor restarts the agent in its turn, if none of its commands run (`restart_in_turn`).
    pub fn restarts_in_turn(&self) -> bool {
        self.restarts_in_turn.load(Ordering::Relaxed)
    }

    /// Notes the MCP servers the agent's session was started with, as its supervisor last heard them.
    pub fn started_with(&self, servers: Option<Vec<String>>) {
        *self.servers.lock().expect("servers lock") = servers;
    }

    /// Notes what the agent's session was started with, as its supervisor keeps it.
    pub fn started_as(&self, ready: &AgentReady) {
        self.started_with(ready.mcp_servers.clone());
        self.started_without(ready.missing.clone());
    }

    /// The endpoints the agent was started without.
    pub fn missing(&self) -> Vec<String> {
        self.missing.lock().expect("missing lock").clone()
    }

    /// Notes the endpoints the agent was started without, as they didn't answer in time.
    pub fn started_without(&self, missing: Vec<String>) {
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

    pub fn endpoints_up(&self) {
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
    pub fn report_checkouts(&self) {
        let _ = self.tx.send(ToSupervisor::ReportCheckouts);
    }

    /// Where the session's kubectl reaches the API server now (`KubeConfig`); older supervisors ignore it.
    pub fn send_kube_config(&self, config: Option<sloppod_protocol::link::KubeConfig>) {
        let _ = self.tx.send(ToSupervisor::KubeConfig(config));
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

    pub fn allow_git_identities(&self) {
        self.git_identities.store(true, Ordering::Relaxed);
    }

    /// Whether the supervisor takes who commits are by as git config (`Launch::git_identities`).
    pub fn takes_git_identities(&self) -> bool {
        self.git_identities.load(Ordering::Relaxed)
    }

    pub fn allow_late_git_identities(&self) {
        self.late_git_identities.store(true, Ordering::Relaxed);
    }

    /// Whether the supervisor takes an agent launched without who commits are by, and identities without a default.
    pub fn takes_late_git_identities(&self) -> bool {
        self.late_git_identities.load(Ordering::Relaxed)
    }

    /// Starts a lookup of who commits are by, which [`Self::set_git_identities`] is given; any earlier one is stale.
    pub fn git_identities_lookup(&self) -> u64 {
        let mut identities = self.identities.lock().unwrap();
        identities.lookup += 1;
        identities.lookup
    }

    /// Whether `lookup` is still the latest.
    pub fn is_latest_git_identities_lookup(&self, lookup: u64) -> bool {
        self.identities.lock().unwrap().lookup == lookup
    }

    /// Notes who commits are by as the agent was launched with on this link (`Launch::git_identities`).
    pub fn launched_with_git_identities(&self, identities: &GitIdentities) {
        self.identities.lock().unwrap().default = Some(identities.default.clone());
    }

    /// Tells the supervisor who commits are by now, as `lookup` found, if it takes that and no later lookup has started.
    /// Says whether it was sent.
    pub fn set_git_identities(&self, lookup: u64, identities: GitIdentities) -> bool {
        let mut sent = self.identities.lock().unwrap();
        if !self.takes_git_identities() || sent.lookup != lookup {
            return false;
        }
        sent.default = Some(identities.default.clone());
        self.tx
            .send(ToSupervisor::GitIdentities(identities))
            .is_ok()
    }

    /// As [`Self::set_git_identities`], for the repositories' identities alone, when the default can't be read: with
    /// the default sent last on this link. Sends nothing when none was.
    pub fn set_git_repo_identities(&self, lookup: u64, repos: Vec<RepoIdentity>) -> bool {
        let sent = self.identities.lock().unwrap();
        if !self.takes_git_identities() || sent.lookup != lookup {
            return false;
        }
        let Some(default) = sent.default.clone() else {
            return false;
        };
        self.tx
            .send(ToSupervisor::GitIdentities(GitIdentities {
                default,
                repos,
            }))
            .is_ok()
    }

    pub fn allow_write_files(&self) {
        self.write_files.store(true, Ordering::Relaxed);
    }

    pub fn allow_streams(&self) {
        self.streams.store(true, Ordering::Relaxed);
    }

    pub fn allow_streams_to(&self) {
        self.streams_to.store(true, Ordering::Relaxed);
    }

    pub fn allow_listings(&self) {
        self.listings.store(true, Ordering::Relaxed);
    }

    /// Asks the supervisor to open a stream (ADR 34), which it dials back with `id` to `to`, or to the replica its link
    /// is on without one, or answers `StreamFailed`.
    pub fn open_stream(
        &self,
        id: Uuid,
        target: StreamTarget,
        to: Option<String>,
    ) -> Result<(), StreamRefused> {
        if !self.streams.load(Ordering::Relaxed)
            || (to.is_some() && !self.streams_to.load(Ordering::Relaxed))
            || (matches!(target, StreamTarget::Listing(_))
                && !self.listings.load(Ordering::Relaxed))
        {
            return Err(StreamRefused::TooOld);
        }
        if !self.up.load(Ordering::SeqCst) {
            return Err(StreamRefused::Starting);
        }
        if self.is_closed()
            || self
                .tx
                .send(ToSupervisor::OpenStream { id, target, to })
                .is_err()
        {
            return Err(StreamRefused::Unlinked);
        }
        Ok(())
    }

    /// The supervisor has the agent up: attached to a running one, or started a new one.
    pub fn set_up(&self) {
        self.up.store(true, Ordering::SeqCst);
    }

    /// Whether the supervisor has the agent up ([`AgentConn::set_up`]): one still preparing the pod or the agent doesn't
    /// follow a `Redirect` yet.
    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::SeqCst)
    }

    /// The supervisor's agent is one it attaches to on its next link: it found it running, or was sent `AgentReady`.
    pub fn set_attachable(&self) {
        self.attachable.store(true, Ordering::SeqCst);
    }

    /// Whether the supervisor would attach to its agent on its next link ([`AgentConn::set_attachable`]), so a
    /// `Redirect` doesn't start it over.
    pub fn attachable(&self) -> bool {
        self.attachable.load(Ordering::SeqCst)
    }

    /// Asks the supervisor to write a sealed file into a checkout (ADR 36), if it writes files and has its agent up;
    /// says whether it was asked. Its answer comes as `FileWritten`.
    pub fn write_file(&self, id: Uuid, dir: String, path: String, content: String) -> bool {
        self.write_files.load(Ordering::Relaxed)
            && self.up.load(Ordering::SeqCst)
            && !self.is_closed()
            && self
                .tx
                .send(ToSupervisor::WriteFile {
                    id,
                    dir,
                    path,
                    content,
                })
                .is_ok()
    }

    /// Asks the supervisor to prepare the pod again now, if it's waiting to after it failed; until the agent is up.
    pub fn retry_launch(&self) {
        if !self.up.load(Ordering::SeqCst) {
            let _ = self.tx.send(ToSupervisor::RetryLaunch);
        }
    }

    /// Asks the supervisor to stop the agent and end the link, so the next link launches it afresh.
    /// Says whether it was asked: not once the link has gone.
    pub fn restart(&self) -> bool {
        self.tx.send(ToSupervisor::Restart).is_ok()
    }

    /// As [`AgentConn::restart`], unless the supervisor finds a command of the agent running (`RestartRefused`).
    pub fn restart_in_turn(&self) -> bool {
        self.tx.send(ToSupervisor::RestartInTurn).is_ok()
    }

    pub fn handle_response(&self, message: &Value) {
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
        self.try_run(command, env, input, timeout)
            .await
            .unwrap_or_else(|Redirected| Err(GONE.to_owned()))
    }

    /// [`AgentConn::run`], telling apart a command refused unsent because the link was redirected ([`Redirected`]):
    /// that one never reached the pod, so it can run at the session's next owner. One sent and then cut off by the link
    /// going fails as disconnected, since it may have run.
    pub async fn try_run(
        &self,
        command: Vec<String>,
        env: Vec<(String, String)>,
        input: String,
        timeout: Duration,
    ) -> Result<Result<String, String>, Redirected> {
        let id = self.next_run.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            // Under the lock `close` clears runs with, so a run is either refused here or failed there.
            let mut runs = self.runs.lock().expect("runs lock");
            if self.is_closed() {
                return self.unsent();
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
            return self.unsent();
        }
        Ok(rx.await.unwrap_or_else(|_| Err(GONE.to_owned())))
    }

    /// What a command that wasn't sent comes to: [`Redirected`] on a redirected link, else disconnected.
    fn unsent(&self) -> Result<Result<String, String>, Redirected> {
        if self.redirected() {
            Err(Redirected)
        } else {
            Ok(Err(GONE.to_owned()))
        }
    }

    pub fn run_result(&self, id: u64, output: Option<String>, error: Option<String>) {
        if let Some(tx) = self.runs.lock().expect("runs lock").remove(&id) {
            let _ = tx.send(output.ok_or_else(|| error.unwrap_or_default()));
        }
    }

    pub fn allow_uploads(&self) {
        self.uploads.store(true, Ordering::Relaxed);
    }

    /// Has the supervisor write an uploaded file to the uploads directory as `name`; where it was written, which is
    /// another name when that one is taken there.
    pub async fn write_upload(
        &self,
        id: Uuid,
        name: &str,
        data: &[u8],
    ) -> Result<String, UploadFailed> {
        use base64::Engine;
        use sloppod_protocol::link::UPLOAD_PIECE;
        if !self.uploads.load(Ordering::Relaxed) {
            return Err(UploadFailed::Refused(
                "the session's pod runs an older sloppod that can't take files; it takes them once it's recreated".into(),
            ));
        }
        let (tx, rx) = oneshot::channel();
        {
            // Under the lock `close` clears writes with, so a write is either refused here or failed there.
            let mut writes = self.writes.lock().expect("writes lock");
            if self.is_closed() {
                return Err(UploadFailed::Gone);
            }
            writes.insert(id, tx);
        }
        let count = data.len().div_ceil(UPLOAD_PIECE).max(1);
        let pieces = data
            .chunks(UPLOAD_PIECE)
            .chain(data.is_empty().then_some(&[][..]));
        for (i, piece) in pieces.enumerate() {
            let sent = self.tx.send(ToSupervisor::Upload {
                id,
                name: name.to_owned(),
                offset: (i * UPLOAD_PIECE) as u64,
                content_b64: base64::engine::general_purpose::STANDARD.encode(piece),
                last: i + 1 == count,
            });
            if sent.is_err() {
                self.writes.lock().expect("writes lock").remove(&id);
                return Err(UploadFailed::Gone);
            }
        }
        match tokio::time::timeout(UPLOAD_TIMEOUT, rx).await {
            Ok(Ok(Ok(path))) => Ok(path),
            Ok(Ok(Err(error))) => Err(UploadFailed::Refused(error)),
            Ok(Err(_)) => Err(UploadFailed::Gone),
            Err(_) => {
                self.writes.lock().expect("writes lock").remove(&id);
                Err(UploadFailed::Refused(
                    "the session's pod didn't say it wrote the file".into(),
                ))
            }
        }
    }

    pub fn upload_written(&self, id: Uuid, path: Option<String>, error: Option<String>) {
        if let Some(tx) = self.writes.lock().expect("writes lock").remove(&id) {
            let _ = tx.send(path.ok_or_else(|| error.unwrap_or_default()));
        }
    }

    /// Whether the link this connection was on has gone.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Fails every outstanding request, run and write; the link is gone.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending.lock().expect("pending lock").clear();
        self.writes.lock().expect("writes lock").clear();
        let mut runs = self.runs.lock().expect("runs lock");
        runs.clear();
    }

    /// Closes the connection and has the link's handler end the link, so the supervisor connects again: this replica no
    /// longer owns the session (ADR 38).
    pub fn drop_link(&self) {
        self.close();
        self.dropped.notify_one();
    }

    pub fn allow_redirect(&self) {
        self.redirects.store(true, Ordering::Relaxed);
    }

    /// Whether the supervisor follows a `Redirect` ([`AgentConn::redirect`]).
    pub fn follows_redirects(&self) -> bool {
        self.redirects.load(Ordering::Relaxed)
    }

    /// Sends the supervisor to the replica at `address`, which is to own the session (ADR 38, "Deploys"). It stops
    /// reading its agent there and ends the link, so what it sent before reaches this replica first, and the rest the
    /// next; the link closes once it has ([`AgentConn::is_closed`]). Nothing is sent on the link after it: what would be
    /// is refused, as on a link that went, so it reaches the agent from the next owner, or its caller tries again. One
    /// that doesn't follow redirects only loses its link, and links again wherever it lands. Says whether the
    /// supervisor was sent on.
    pub fn redirect(&self, address: String) -> bool {
        // Marked as it's queued: the link may end as soon as the supervisor reads it, and its handler is to find it
        // redirected then, not detach it as a link that went.
        if self.redirects.load(Ordering::Relaxed) && self.tx.redirect(address) {
            return true;
        }
        self.drop_link();
        false
    }

    /// Whether the link was ended with a `Redirect` ([`AgentConn::redirect`]), which is to reach the supervisor before
    /// the link closes. Nothing more is sent on it.
    pub fn redirected(&self) -> bool {
        self.tx.redirected()
    }

    /// Whether the link's handler has finished with it ([`LinkOver`]): unlike [`AgentConn::is_closed`], which a dropped
    /// link sets at once, nothing it was still handling of the supervisor's messages writes anything after this.
    pub fn link_over(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }

    /// Returns once the runtime dropped the link ([`AgentConn::drop_link`]).
    pub async fn link_dropped(&self) {
        self.dropped.notified().await
    }
}

/// Held by a link's handler from attaching its agent until it returns: marks the connection's link over
/// ([`AgentConn::link_over`]) as it's dropped.
pub struct LinkOver(pub Arc<AgentConn>);

impl Drop for LinkOver {
    fn drop(&mut self) {
        self.0.over.store(true, Ordering::SeqCst);
    }
}

/// Routes an ACP message from the agent: requests and notifications to the hub, responses to their caller.
pub async fn from_agent(hub: &Arc<Hub>, session_id: Uuid, agent: &Arc<AgentConn>, message: Value) {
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

/// How long the supervisor may take to say it wrote an uploaded file, once all of it is sent.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// Why an uploaded file isn't in the pod.
#[derive(Debug)]
pub enum UploadFailed {
    /// The link went: the file goes with the prompt on the next one.
    Gone,
    /// The supervisor can't or didn't write it, and why.
    Refused(String),
}

/// Why the supervisor wasn't asked to open a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StreamRefused {
    #[error(
        "the session's pod is too old to open streams; it gets a newer one when it's next recreated"
    )]
    TooOld,
    #[error("the session's pod is still starting")]
    Starting,
    #[error("the session's pod isn't connected to sloppod right now")]
    Unlinked,
}
