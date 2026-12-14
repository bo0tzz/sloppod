//! `/acp`: the runtime as an ACP agent towards UIs (ADR 9, `docs/api.md`).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::link::RpcError;
use crate::session::{Hub, Replay, UiEvent, event_time, session_update_at};
use crate::users::User;
use crate::{AppState, db, quota, traces};
use sloppod_base::api_error::ErrorKind;
use sloppod_session::handle::{Followed, Source};

pub async fn handler(
    State(state): State<AppState>,
    User(user): User,
    request: traces::Request,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let opened = request.context();
    ws.max_message_size(64 << 20)
        .on_upgrade(move |socket| run(state, user, agent, opened, socket))
}

/// One UI connection.
struct Conn {
    /// Names the connection in the log, e.g. as the one that cancelled a turn or answered a permission request.
    id: Uuid,
    state: AppState,
    /// Every session this connection touches must be theirs (ADR 23).
    user: String,
    outlet: Arc<Outlet>,
    loaded: Mutex<HashMap<Uuid, JoinHandle<()>>>,
    /// Set as the connection ends, under `loaded`'s lock.
    closed: std::sync::atomic::AtomicBool,
    /// Ends the connection: a UI that fell too far behind reconnects and replays rather than missing updates.
    drop_connection: tokio::sync::Notify,
    /// The connection's span, as a traceparent, while the runtime traces: a prompt that says no span of its own
    /// sent it links its turn to this one.
    traceparent: Option<String>,
}

/// What a connection sends its UI, with the requests it has open on it.
pub(crate) struct Outlet {
    /// Bounded, so a UI that reads slowly slows its replay down rather than having it pile up here.
    out: mpsc::Sender<Value>,
    /// Our outgoing permission requests: UI request id -> (session, permission).
    permissions: Mutex<HashMap<i64, (Uuid, u64)>>,
    next_id: std::sync::atomic::AtomicI64,
}

impl Conn {
    async fn send(&self, message: Value) {
        self.outlet.send(message).await;
    }

    async fn reply(&self, id: Value, result: Result<Value, RpcError>) {
        self.send(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        })
        .await;
    }
}

impl Outlet {
    pub(crate) fn new(out: mpsc::Sender<Value>) -> Self {
        Self {
            out,
            permissions: Mutex::default(),
            next_id: std::sync::atomic::AtomicI64::new(1),
        }
    }

    async fn send(&self, message: Value) {
        let _ = self.out.send(message).await;
    }

    /// The session and request the UI's answer to its request `id` is for, if it's still open on this connection.
    pub(crate) async fn answered(&self, id: i64) -> Option<(Uuid, u64)> {
        self.permissions.lock().await.get(&id).copied()
    }

    async fn send_permission(&self, session: Uuid, pid: u64, method: String, params: Value) {
        let id = {
            let mut permissions = self.permissions.lock().await;
            // Sent already: it was open as the UI loaded the session, and came from its updates too.
            if permissions.values().any(|open| *open == (session, pid)) {
                return;
            }
            let id = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            permissions.insert(id, (session, pid));
            id
        };
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
    }

    /// Passes session `session`'s updates on to the UI from where they're made (ADR 38, "/acp"): this replica's hub
    /// while it owns the session or nobody does, the owner's over the peer link while another replica does. When the
    /// owner changes (a claim is announced, or the updates end where they came from), it follows the session at its new
    /// owner from the last update it passed on, `last`: the log's updates since, then the open requests and the queue
    /// again. The UI sees a pause, not a reload.
    /// Returns when the UI is better off reloading the session.
    pub(crate) async fn follow(&self, hub: &Arc<Hub>, session: Uuid, mut followed: Feed) {
        loop {
            let local_closed = match self.forward(hub, session, &mut followed).await {
                Next::Follow { local_closed } => local_closed,
                Next::Reload => return,
            };
            if !self
                .follow_again(hub, session, &mut followed, local_closed)
                .await
            {
                return;
            }
        }
    }

    /// Passes on what comes from where `followed` follows the session, until it's to be followed elsewhere.
    async fn forward(&self, hub: &Arc<Hub>, session: Uuid, followed: &mut Feed) -> Next {
        loop {
            let remote = followed.remote();
            let event = tokio::select! {
                event = followed.local.recv() => match event {
                    // Here while the session's owner is another replica: only what this replica tells its UIs itself,
                    // not the owner's state, such as a queue it held before another replica took the session over.
                    Ok(UiEvent::Notification { message, .. })
                        if remote.is_some() && message["method"] == "_sloppod/queue" =>
                    {
                        continue;
                    }
                    Ok(event @ UiEvent::Notification { seq: None, .. }) => event,
                    Ok(_) if remote.is_some() => continue,
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(%session, skipped = n, "UI fell behind; dropping it so it reloads");
                        return Next::Reload;
                    }
                    // The session was dropped here: another replica owns it now, or this one stepped down.
                    Err(broadcast::error::RecvError::Closed) => return Next::Follow { local_closed: true },
                },
                event = next_remote(&mut followed.source) => match event {
                    Some(Followed::Event(event)) => event,
                    Some(Followed::Lagged) => {
                        tracing::warn!(%session, "UI fell behind the session's owner; dropping it so it reloads");
                        return Next::Reload;
                    }
                    // The owner stopped sending them: it lost the session, or the link to it dropped.
                    None => return Next::Follow { local_closed: false },
                },
                claimed = followed.claims.recv() => match claimed {
                    Ok(id) if id != session => continue,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        match hub.follows_at(session).await {
                            Ok(at) if at == remote => continue,
                            _ => return Next::Follow { local_closed: false },
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Next::Reload,
                },
            };
            self.pass(session, event, &mut followed.last).await;
        }
    }

    /// Follows the session again from where its owner is now, catching the UI up from the log; `false` when the UI is
    /// better off reloading it: this replica stepped down, the owner can't be reached for a while, or the UI missed
    /// more than a page.
    async fn follow_again(
        &self,
        hub: &Arc<Hub>,
        session: Uuid,
        followed: &mut Feed,
        local_closed: bool,
    ) -> bool {
        // A replica that stepped down closes its UIs' connections (ADR 38).
        if hub.stepped_down() {
            return false;
        }
        if local_closed {
            followed.local = hub.subscribe(session);
        }
        // Done with where it followed the session before, which ends that subscription.
        followed.source = Source::Local;
        let deadline = tokio::time::Instant::now() + FOLLOW_FOR;
        let following = loop {
            let error = match tokio::time::timeout_at(deadline, hub.follow(session)).await {
                Ok(Ok(following)) => break following,
                Ok(Err(e)) => e.message,
                Err(_) => "timed out".into(),
            };
            // A replica that stepped down meanwhile closes its UIs' connections all the same.
            if hub.stepped_down() || tokio::time::Instant::now() + FOLLOW_AGAIN_AFTER >= deadline {
                tracing::warn!(%session, error, "following the session at its owner; dropping the UI so it reloads");
                return false;
            }
            tokio::time::sleep(FOLLOW_AGAIN_AFTER).await;
        };
        // Stepped down while it looked: the connection closes (its loop hears of it too).
        if hub.stepped_down() {
            return false;
        }
        let missed = match hub.last_event(session).await {
            Ok(until) => hub
                .events_after(session, followed.last, until + 1, HISTORY_PAGE + 1)
                .await
                .map(|missed| (until, missed)),
            Err(e) => Err(e),
        };
        let (until, missed) = match missed {
            Ok(missed) if missed.1.len() as i64 <= HISTORY_PAGE => missed,
            Ok(_) => return false,
            Err(e) => {
                tracing::warn!(%session, error = %e, "reading what a UI missed");
                return false;
            }
        };
        for (seq, at, update) in &missed {
            self.send(session_update_at(session, *seq, *at, update))
                .await;
        }
        followed.last = followed.last.max(until);
        // The open requests as the owner numbers them now: the UI drops those it has, and gets them again.
        let stale: Vec<i64> = {
            let mut permissions = self.permissions.lock().await;
            let stale = permissions
                .iter()
                .filter(|(_, (s, _))| *s == session)
                .map(|(request_id, _)| *request_id)
                .collect();
            permissions.retain(|_, (s, _)| *s != session);
            stale
        };
        for request_id in stale {
            self.send(json!({
                "jsonrpc": "2.0",
                "method": "_sloppod/permission_resolved",
                "params": {"sessionId": session, "toolCallId": null, "requestId": request_id},
            }))
            .await;
        }
        self.send(following.replay.queue).await;
        for (pid, method, params) in following.replay.permissions {
            self.send_permission(session, pid, method, params).await;
        }
        followed.source = following.source;
        true
    }

    /// Sends the UI one of the session's updates; a recorded one it was already sent is left out.
    async fn pass(&self, session: Uuid, event: UiEvent, last: &mut i64) {
        match event {
            UiEvent::Notification { seq, message } => {
                if let Some(seq) = seq {
                    if seq <= *last {
                        return;
                    }
                    *last = seq;
                }
                self.send(message).await;
            }
            UiEvent::PermissionRequest { id, method, params } => {
                self.send_permission(session, id, method, params).await
            }
            UiEvent::PermissionResolved { id, tool_call_id } => {
                let request_id = {
                    let mut permissions = self.permissions.lock().await;
                    let request_id = permissions
                        .iter()
                        .find(|(_, (s, p))| *s == session && *p == id)
                        .map(|(request_id, _)| *request_id);
                    permissions.retain(|_, (s, p)| !(*s == session && *p == id));
                    request_id
                };
                self.send(json!({
                    "jsonrpc": "2.0",
                    "method": "_sloppod/permission_resolved",
                    "params": {"sessionId": session, "toolCallId": tool_call_id, "requestId": request_id},
                }))
                .await;
            }
        }
    }
}

impl Conn {
    /// Replays a session; returns the load response, the permission requests still open and the queue, which go out
    /// with it, and the session's feed from then on.
    async fn load(
        self: &Arc<Self>,
        session: Uuid,
        after: Option<i64>,
    ) -> Result<(Value, Vec<(u64, String, Value)>, Value, Feed), RpcError> {
        if db::owned_session(&self.state.db, session, &self.user)
            .await
            .map_err(RpcError::internal)?
            .is_none()
        {
            return Err(RpcError::of(ErrorKind::Invalid, "unknown session"));
        }
        let (followed, replay) = Feed::start(&self.state.hub, session).await?;
        let until = followed.last;
        let (latest, resumed) = replay_page(&self.state.hub, session, until, after)
            .await
            .map_err(RpcError::internal)?;
        for (seq, at, update) in &latest {
            self.send(session_update_at(session, *seq, *at, update))
                .await;
        }
        let mut response = replay.agent_state;
        if let Some(response) = response.as_object_mut() {
            // Resumed: what was sent begins where the UI's own copy ends, so the boundary for older pages is still
            // the one it holds, not the one a page would give it (#449).
            let meta = if resumed {
                json!({"resumed": true})
            } else {
                json!({"resumed": false, "historyBefore": older_than(&latest)})
            };
            response.insert("_meta".into(), json!({"sloppod": meta}));
        }
        Ok((response, replay.permissions, replay.queue, followed))
    }

    /// Follows session `session` on this connection with `feed`, once `go` says what the load sends is out (or it's
    /// dropped), so what the feed holds by then comes after it. Nothing, if the connection has closed meanwhile: the
    /// feed goes, ending its subscription.
    async fn install(self: &Arc<Self>, session: Uuid, feed: Feed, go: oneshot::Receiver<()>) {
        let mut loaded = self.loaded.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let conn = self.clone();
        let task = tokio::spawn(async move {
            let _ = go.await;
            conn.outlet.follow(&conn.state.hub, session, feed).await;
            conn.drop_connection.notify_one();
        });
        if let Some(old) = loaded.insert(session, task) {
            old.abort();
        }
    }

    /// A page of the session's log before `before`, for a UI scrolling back.
    async fn history(&self, session: Uuid, params: &Value) -> Result<Value, RpcError> {
        let before = params["before"]
            .as_i64()
            .ok_or_else(|| RpcError::of(ErrorKind::Invalid, "`before` is required"))?;
        let page = self
            .state
            .hub
            .events_before(session, before, HISTORY_PAGE)
            .await
            .map_err(RpcError::internal)?;
        let before = older_than(&page);
        let times: Vec<String> = page.iter().map(|(_, at, _)| event_time(*at)).collect();
        // Each update's own sequence number, in step with them and their times: one sequence serves every session, so a
        // session's are not consecutive, and a UI joining a page onto what it has needs the real ones (#93).
        let seqs: Vec<i64> = page.iter().map(|(seq, _, _)| *seq).collect();
        let updates: Vec<Value> = page.into_iter().map(|(_, _, update)| update).collect();
        Ok(json!({"updates": updates, "at": times, "seqs": seqs, "before": before}))
    }

    async fn handle_request(self: Arc<Self>, id: Value, method: String, params: Value) {
        let session = params["sessionId"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok());
        if let ("session/load" | "session/resume", Some(session)) = (method.as_str(), session) {
            // How far the UI's own copy goes (`_meta.sloppod.after`), when it has one: it's sent only what it missed
            // rather than the latest page again (#449).
            let after = params["_meta"]["sloppod"]["after"].as_i64();
            match self.load(session, after).await {
                Ok((state, permissions, queue, feed)) => {
                    // Loaded before the response goes, so the UI's next request finds it so, and followed once all of
                    // this is out: an update the feed holds meanwhile, such as a request in `permissions` resolved
                    // while the history went out, comes after it.
                    let (go, wait) = oneshot::channel();
                    self.install(session, feed, wait).await;
                    // The queue before the response, so a UI that finished loading knows what's waiting, e.g. to
                    // tell whether a message it sent before reconnecting arrived.
                    self.send(queue).await;
                    self.reply(id, Ok(state)).await;
                    for (pid, method, params) in permissions {
                        self.outlet
                            .send_permission(session, pid, method, params)
                            .await;
                    }
                    let _ = go.send(());
                }
                Err(e) => self.reply(id, Err(e)).await,
            }
            return;
        }
        // The UI is done with a session (it moved on to another): no more of its events or requests on this connection.
        // What it left open waits in the hub and comes with the next load.
        if let ("session/close", Some(session)) = (method.as_str(), session) {
            if let Some(task) = self.loaded.lock().await.remove(&session) {
                task.abort();
            }
            self.outlet
                .permissions
                .lock()
                .await
                .retain(|_, (s, _)| *s != session);
            self.reply(id, Ok(json!({}))).await;
            return;
        }
        // Loading checks ownership, so sessions a connection loaded are the ones it may act on.
        if let Some(session) = session
            && !self.loaded.lock().await.contains_key(&session)
        {
            self.reply(
                id,
                Err(RpcError::of(ErrorKind::Invalid, "load the session first")),
            )
            .await;
            return;
        }
        // Links to files uploaded to the session become the blocks the agent is sent, before anything keeps them.
        let mut params = params;
        if matches!(method.as_str(), "session/prompt" | "_sloppod/edit_message") {
            self.sent_from(&mut params, session);
        }
        if let ("session/prompt" | "_session/steering" | "_sloppod/edit_message", Some(session)) =
            (method.as_str(), session)
            && let Some(blocks) = params["prompt"].as_array_mut()
            && let Err(e) =
                crate::uploads::resolve(&self.state.db, &self.user, session, blocks).await
        {
            self.reply(id, Err(e.into_api().into())).await;
            return;
        }
        let result = match (method.as_str(), session) {
            ("initialize", _) => Ok(self.initialize()),
            ("authenticate", _) => Ok(json!({})),
            ("session/list", _) => self.list().await,
            ("_sloppod/history", Some(session)) => self.history(session, &params).await,
            ("session/new", _) => Err(RpcError::new(
                -32601,
                "create sessions with POST /api/v1/sessions",
            )),
            (method, Some(session)) if ACTS.contains(&method) => {
                act_at_owner(&self.state, session, method, params).await
            }
            (_, None) if method.starts_with("session/") || method.starts_with("_session/") => Err(
                RpcError::of(ErrorKind::Invalid, "missing or invalid sessionId"),
            ),
            _ => Err(RpcError::new(-32601, format!("{method} is not supported"))),
        };
        self.reply(id, result).await;
    }

    fn initialize(&self) -> Value {
        let agent = self
            .state
            .hub
            .agent_capabilities()
            .unwrap_or_else(|| json!({}));
        let mut capabilities = agent["agentCapabilities"].clone();
        if capabilities.is_null() {
            capabilities = json!({"promptCapabilities": {"image": true, "embeddedContext": true}});
        }
        capabilities["loadSession"] = json!(true);
        let mut meta = agent["_meta"].clone();
        if meta.is_null() {
            meta = json!({});
        }
        meta["steering"] = json!({"supported": true});
        json!({
            "protocolVersion": 1,
            "agentCapabilities": capabilities,
            "agentInfo": {"name": "sloppod", "version": env!("CARGO_PKG_VERSION")},
            "authMethods": [],
            "_meta": meta,
        })
    }

    async fn list(&self) -> Result<Value, RpcError> {
        let sessions = db::list_sessions(&self.state.db, &self.user)
            .await
            .map_err(RpcError::internal)?;
        let shown = self.state.hub.sessions_api(&sessions).await;
        let listed: Vec<Value> = sessions
            .iter()
            .zip(shown)
            .map(|(s, shown)| {
                json!({
                    "sessionId": s.id,
                    "cwd": "/",
                    "title": s.title,
                    "updatedAt": s.updated_at.to_rfc3339(),
                    "_meta": {"sloppod": shown},
                })
            })
            .collect();
        Ok(json!({"sessions": listed}))
    }

    async fn handle_response(&self, message: &Value) {
        let Some(id) = message["id"].as_i64() else {
            return;
        };
        let Some((session, pid)) = self.outlet.answered(id).await else {
            return;
        };
        let result = match message.get("error") {
            Some(error) => Err(RpcError::new(
                error["code"].as_i64().unwrap_or(-32603),
                error["message"].as_str().unwrap_or("error"),
            )),
            None => Ok(message["result"].clone()),
        };
        self.state
            .hub
            .answer_permission(session, pid, result, &format!("UI connection {}", self.id))
            .await;
    }
}

/// Where a UI follows one session's updates, and how far it has them ([`Conn::follow`]).
pub(crate) struct Feed {
    /// This replica's hub: the session's updates while it owns the session or nobody does, and what it tells the
    /// session's UIs itself while another replica does.
    local: broadcast::Receiver<UiEvent>,
    /// Sessions whose lease a replica claimed.
    claims: broadcast::Receiver<Uuid>,
    source: Source,
    /// The latest recorded update passed on.
    last: i64,
}

impl Feed {
    /// Starts following session `session` for a UI here: the feed, from the end of the log as it is now, and what the
    /// UI is sent besides the log.
    pub(crate) async fn start(hub: &Arc<Hub>, session: Uuid) -> Result<(Self, Replay), RpcError> {
        // Subscribe before reading the log, so nothing falls between the two; the sequence filter drops overlap. Claims
        // are heard from before the owner is looked up, so a change of owner after it isn't missed.
        let local = hub.subscribe(session);
        let claims = hub.claims();
        // A session another replica is claiming is followed there once it has loaded what it left in the store; one
        // whose owner can't be reached is looked for again, as its lease lapses and another replica claims it.
        let deadline = tokio::time::Instant::now() + START_WITHIN;
        let following = loop {
            match hub.follow(session).await {
                // An owner that died moments ago still holds the lease until it lapses, and can't be reached.
                Err(e)
                    if (e.is_moved() || e.code == ErrorKind::Unavailable.rpc_code())
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(START_AGAIN_AFTER).await;
                }
                followed => break followed?,
            }
        };
        // What's recorded after this comes from the subscription.
        let last = hub.last_event(session).await.map_err(RpcError::internal)?;
        let feed = Self {
            local,
            claims,
            source: following.source,
            last,
        };
        Ok((feed, following.replay))
    }

    /// The replica it follows the session at, if not this one.
    fn remote(&self) -> Option<Uuid> {
        match &self.source {
            Source::Local => None,
            Source::Remote { replica, .. } => Some(*replica),
        }
    }
}

/// The next update from another replica, where `source` is one; never otherwise.
async fn next_remote(source: &mut Source) -> Option<Followed> {
    match source {
        Source::Remote { events, .. } => events.recv().await,
        Source::Local => std::future::pending().await,
    }
}

/// Why a UI's following of a session stopped ([`Conn::forward`]).
enum Next {
    /// To follow it again from its owner now; this replica dropped its entry for the session if `local_closed`.
    Follow { local_closed: bool },
    /// To drop the connection, so the UI reloads.
    Reload,
}

/// How long a UI following a session waits before looking for its owner again, when it couldn't be reached.
const FOLLOW_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a load waits for a session's owner that is still claiming it or can't be reached (past the time a dead
/// owner's lease lapses in), and how often it looks again meanwhile.
const START_WITHIN: std::time::Duration = std::time::Duration::from_secs(25);
const START_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_millis(200);
/// How long it looks before the UI is dropped to reload: past the time a dead owner's leases lapse in.
const FOLLOW_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// How many recorded updates a UI gets at once: the latest when it loads a session, then each older page.
const HISTORY_PAGE: i64 = 2000;

impl Conn {
    /// Says which span sent a prompt, as `_meta.traceparent` where ACP reserves it, for the turn that takes it to link
    /// to; it goes on to the session's owner with the prompt. When the UI gave one (its user's action), a
    /// `sloppod.acp.prompt` span under it, linking to the connection's, so the turn links to a span that's exported;
    /// otherwise the connection's. The span marks the message's receipt: it ends at once, and doesn't time admission.
    fn sent_from(&self, params: &mut Value, session: Option<Uuid>) {
        let Some(connection) = &self.traceparent else {
            return;
        };
        let action = params["_meta"]["traceparent"]
            .as_str()
            .and_then(traces::remote);
        let received = action.and_then(|action| {
            let mut attributes = vec![
                opentelemetry::KeyValue::new("enduser.id", self.user.clone()),
                opentelemetry::KeyValue::new("sloppod.acp.connection.id", self.id.to_string()),
            ];
            attributes.extend(
                session.map(|s| opentelemetry::KeyValue::new("sloppod.session.id", s.to_string())),
            );
            self.state
                .traces
                .received(
                    "sloppod.acp.prompt",
                    &action,
                    traces::remote(connection),
                    attributes,
                )
                .traceparent()
        });
        set_traceparent(params, received.as_deref().unwrap_or(connection));
    }
}

/// Sets a message's `_meta.traceparent`, in place of any it had.
fn set_traceparent(params: &mut Value, traceparent: &str) {
    if let Some(meta) = params.as_object_mut().and_then(|object| {
        object
            .entry("_meta")
            .or_insert_with(|| json!({}))
            .as_object_mut()
    }) {
        meta.insert("traceparent".to_owned(), json!(traceparent));
    }
}

/// A UI's requests that act on a session's live state, which run at the session's owner (ADR 38).
const ACTS: &[&str] = &[
    "session/prompt",
    "_sloppod/edit_message",
    "_session/steering",
    "_sloppod/steer_queued",
    "_sloppod/remove_queued",
    "session/set_config_option",
];

/// Runs one of [`ACTS`] at the session's owner: forwarded if that's another replica, else here.
async fn act_at_owner(
    state: &AppState,
    session: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = state
        .hub
        .forward(session, || sloppod_session::handle::Call::Acp {
            method: method.to_owned(),
            params: params.clone(),
        })
        .await?;
    match forwarded {
        Some(answer) => Ok(answer),
        None => act(state, session, method, params).await,
    }
}

/// Runs one of [`ACTS`] on a session this replica owns, as the UI asked, on whichever replica it asked.
pub async fn act(
    state: &AppState,
    session: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let hub = &state.hub;
    match method {
        "session/prompt" | "_sloppod/edit_message" => {
            // A model the user picked that needs the agent started again is moved onto first (#461), for a new
            // message, an edited one too (#47): one sent again is answered as before, and moves nothing.
            // An edit that would be refused has none of a message's side effects: it's checked first (#47).
            let checked = match method {
                "_sloppod/edit_message" => hub.may_edit(session, &params).await,
                _ => Ok(()),
            };
            let moved = match checked {
                Ok(()) => hub.is_new_prompt(session, &params).await,
                Err(e) => Err(e),
            };
            let moved = match moved {
                Ok(true) => {
                    crate::lifecycle::user_spoke(state, session).await;
                    crate::sent_links::sent(state, session, &params["prompt"]).await;
                    crate::endpoint::apply_pending(state, session).await
                }
                Ok(false) => Ok(()),
                Err(e) => Err(e),
            };
            match moved {
                Ok(()) if method == "session/prompt" => hub.prompt(session, params).await,
                Ok(()) => hub.edit_message(session, params).await,
                Err(e) => Err(e),
            }
        }
        "_session/steering" => {
            crate::lifecycle::user_spoke(state, session).await;
            crate::sent_links::sent(state, session, &params["prompt"]).await;
            hub.steer(session, params).await
        }
        "_sloppod/steer_queued" => hub.steer_queued(session, params).await,
        "_sloppod/remove_queued" => hub.remove_queued(session, params).await,
        "session/set_config_option" => {
            // To or from an endpoint's model, the runtime moves the session itself, at its next message (#461).
            let endpoint = match (params["configId"].as_str(), params["value"].as_str()) {
                (Some("model"), Some(value)) => {
                    crate::endpoint::choose(state, session, value).await
                }
                _ => None,
            };
            match endpoint {
                Some(result) => result,
                None => hub.set_config_option(session, params).await,
            }
        }
        _ => Err(RpcError::new(-32601, format!("{method} is not supported"))),
    }
}

/// Where the page before `page` ends, if there may be one: a full page may have more before it.
fn older_than(page: &[(i64, DateTime<Utc>, Value)]) -> Option<i64> {
    (page.len() as i64 == HISTORY_PAGE).then(|| page[0].0)
}

/// What a load sends: only what came after the sequence the UI already has, when the log still holds that point and
/// what came after it fits in a page; otherwise the latest page, whole. Whether it's the former, so the UI knows to
/// join the updates onto what it has rather than start over — and that the boundary for older pages is still its own
/// (#449). A page is bounded by `until`, what the log held when the connection subscribed, so nothing is sent twice.
async fn replay_page(
    hub: &Hub,
    session: Uuid,
    until: i64,
    after: Option<i64>,
) -> Result<(Vec<(i64, DateTime<Utc>, Value)>, bool), sqlx::Error> {
    if let Some(after) = after
        // A sequence the log doesn't hold — an older one that was dropped, or one that was never this session's —
        // can't be resumed from: what lies between it and the log's start is gone (#449).
        && hub.has_event(session, after).await?
    {
        let missed = hub
            .events_after(session, after, until + 1, HISTORY_PAGE + 1)
            .await?;
        // Further behind than a page: the UI is better served by the latest page than by a catch-up of any length.
        if missed.len() as i64 <= HISTORY_PAGE {
            return Ok((missed, true));
        }
    }
    let latest = hub.events_before(session, until + 1, HISTORY_PAGE).await?;
    Ok((latest, false))
}

/// Sends the connection each change of one of its owner's sessions, as a `_sloppod/session` notification: the session
/// as the API shows it, `waiting` included. A connection that falls behind is told to reconnect, so it fetches the
/// list again rather than miss one.
async fn forward_sessions(conn: &Conn, mut changes: broadcast::Receiver<Uuid>) {
    loop {
        let id = match changes.recv().await {
            Ok(id) => id,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                return conn.drop_connection.notify_one();
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let row = match db::get_session(&conn.state.db, id).await {
            Ok(Some(row)) if row.owner == conn.user => row,
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "reading a changed session to push it");
                continue;
            }
        };
        let session = conn.state.hub.session_api(&row).await;
        conn.send(
            json!({"jsonrpc": "2.0", "method": "_sloppod/session", "params": {"session": session}}),
        )
        .await;
    }
}

async fn run(
    state: AppState,
    user: String,
    agent: String,
    opened: Option<opentelemetry::trace::SpanContext>,
    socket: WebSocket,
) {
    let _open = state.connections.acp.open();
    let connected_at = Utc::now();
    let (mut sink, mut stream) = socket.split();
    let (out, mut rx) = mpsc::channel::<Value>(64);
    // A replica that drains closes the connection with "going away" (ADR 38, "Deploys"): the UI reconnects to another.
    let (go_away, mut gone) = oneshot::channel::<()>();
    let mut writer = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                message = rx.recv() => message,
                _ = &mut gone => {
                    let _ = sink
                        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                            code: axum::extract::ws::close_code::AWAY,
                            reason: "this runtime replica is stopping".into(),
                        })))
                        .await;
                    break;
                }
            };
            let Some(message) = message else { break };
            if sink
                .send(Message::Text(message.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let id = Uuid::new_v4();
    tracing::info!(connection = %id, %user, user_agent = %agent, "UI connected");
    let traceparent = state
        .traces
        .on()
        .then(|| traces::traceparent_of(&traces::acp_connection(id)))
        .flatten();
    let conn = Arc::new(Conn {
        id,
        state,
        user,
        outlet: Arc::new(Outlet::new(out)),
        loaded: Mutex::default(),
        closed: std::sync::atomic::AtomicBool::new(false),
        drop_connection: tokio::sync::Notify::new(),
        traceparent,
    });
    // The owner's quota changes, whatever session the connection shows, or none: the usage meters follow them.
    let quotas = {
        let conn = conn.clone();
        let changes = conn.state.quotas.subscribe();
        tokio::spawn(async move {
            let out = conn.outlet.out.clone();
            quota::forward(&conn.user, changes, out, || {
                conn.drop_connection.notify_one()
            })
            .await
        })
    };
    // The owner's spend on endpoint models, likewise (#461).
    let spend = {
        let conn = conn.clone();
        let changes = conn.state.spending.subscribe();
        tokio::spawn(async move {
            let out = conn.outlet.out.clone();
            crate::spend::forward(&conn.user, changes, out, || {
                conn.drop_connection.notify_one()
            })
            .await
        })
    };
    // The owner's sessions as they change, whichever one the connection shows, or none: the session list follows them.
    let sessions = {
        let conn = conn.clone();
        let changes = conn.state.hub.changed_sessions();
        tokio::spawn(async move { forward_sessions(&conn, changes).await })
    };
    // Something another replica said went unheard (ADR 38): the UI reconnects and reads everything again, as when it
    // falls behind.
    let mut missed = conn.state.fanout.missed();
    // A replica that steps down closes its UIs' connections (ADR 38), loaded sessions or not, and takes none while
    // it's stepped down: they reconnect to another.
    let mut step_downs = conn.state.hub.step_downs();
    let stepped_down = conn.state.hub.stepped_down();
    let mut going_away = conn.state.hub.going_away();
    let ended = loop {
        if stepped_down {
            break "stepped_down";
        }
        if *going_away.borrow() {
            break "going_away";
        }
        let message = tokio::select! {
            message = stream.next() => message,
            _ = conn.drop_connection.notified() => break "fell_behind",
            _ = missed.recv() => break "missed_updates",
            _ = step_downs.recv() => break "stepped_down",
            _ = going_away.wait_for(|away| *away) => break "going_away",
        };
        let message = match message {
            Some(Ok(message)) => message,
            Some(Err(_)) => break "error",
            None => break "closed",
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => break "closed",
            _ => continue,
        };
        let Ok(message) = serde_json::from_str::<Value>(&text) else {
            conn.send(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}))
                .await;
            continue;
        };
        match (
            message.get("method").and_then(Value::as_str),
            message.get("id"),
        ) {
            (Some(method), Some(id)) => {
                tokio::spawn(conn.clone().handle_request(
                    id.clone(),
                    method.to_owned(),
                    message.get("params").cloned().unwrap_or(json!({})),
                ));
            }
            (Some("session/cancel"), None) => {
                if let Some(session) = message["params"]["sessionId"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    && conn.loaded.lock().await.contains_key(&session)
                {
                    conn.state
                        .hub
                        .cancel(session, &format!("UI connection {}", conn.id))
                        .await;
                }
            }
            (Some(_), None) => {}
            (None, Some(_)) => conn.handle_response(&message).await,
            (None, None) => {}
        }
    };
    {
        // Under the lock, so a load still on its way follows nothing once it's done.
        let mut loaded = conn.loaded.lock().await;
        conn.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        for (_, task) in loaded.drain() {
            task.abort();
        }
    }
    quotas.abort();
    spend.abort();
    sessions.abort();
    if ended == "going_away" {
        let _ = go_away.send(());
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
    } else {
        writer.abort();
    }
    tracing::info!(connection = %conn.id, ended, "UI disconnected");
    conn.state
        .traces
        .write(connection_span(&conn, connected_at, opened, ended));
}

/// The span of a UI's connection, written as it closes: from `connected_at` to now, linking to `opened`, the request
/// that opened it, and with how it `ended`.
fn connection_span(
    conn: &Conn,
    connected_at: DateTime<Utc>,
    opened: Option<opentelemetry::trace::SpanContext>,
    ended: &'static str,
) -> traces::Written {
    let mut span = traces::Written::new("sloppod.acp.connection", connected_at, Utc::now())
        .attribute("enduser.id", conn.user.clone())
        .attribute("sloppod.acp.connection.id", conn.id.to_string())
        .attribute("sloppod.acp.end", ended);
    span.context = Some(traces::acp_connection(conn.id));
    span.kind = opentelemetry::trace::SpanKind::Server;
    span.links.extend(opened);
    span
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SessionStore;
    use crate::store::memory::MemoryStore;

    #[test]
    fn a_prompts_sender_replaces_what_the_ui_said_and_keeps_the_rest() {
        let ours = "00-11111111111111111111111111111111-1111111111111111-01";
        let mut given = json!({"prompt": [], "_meta": {"traceparent": "not one", "sloppod": {"messageId": "m"}}});
        set_traceparent(&mut given, ours);
        assert_eq!(given["_meta"]["traceparent"], ours);
        assert_eq!(given["_meta"]["sloppod"]["messageId"], "m");
        let mut bare = json!({"prompt": []});
        set_traceparent(&mut bare, ours);
        assert_eq!(bare["_meta"]["traceparent"], ours);
    }

    /// Records `count` updates in a session's log and gives back their sequence numbers.
    async fn record(store: &MemoryStore, session: Uuid, count: usize) -> Vec<i64> {
        let mut seqs = Vec::new();
        for n in 0..count {
            let (seq, _) = store
                .append_event(
                    session,
                    &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": n.to_string()}}),
                    None,
                )
                .await
                .unwrap()
                .written()
                .unwrap();
            seqs.push(seq);
        }
        seqs
    }

    #[tokio::test]
    async fn a_load_after_a_sequence_replays_only_what_came_after_it() {
        let store = Arc::new(MemoryStore::default());
        let hub = Hub::new(store.clone());
        let session = Uuid::new_v4();
        // Another session's events in between, as the log's one sequence leaves a session's own numbers with gaps.
        let other = record(&store, Uuid::new_v4(), 2).await;
        let seqs = record(&store, session, 5).await;

        let (replayed, resumed) = replay_page(&hub, session, seqs[4], Some(seqs[2]))
            .await
            .unwrap();

        assert!(resumed);
        let replayed: Vec<i64> = replayed.iter().map(|(seq, _, _)| *seq).collect();
        // This session's own newer events, and nothing of the other session's in between.
        assert_eq!(replayed, seqs[3..]);
        assert!(!replayed.contains(&other[1]));
    }

    #[tokio::test]
    async fn a_load_after_the_last_sequence_replays_nothing() {
        let store = Arc::new(MemoryStore::default());
        let hub = Hub::new(store.clone());
        let session = Uuid::new_v4();
        let seqs = record(&store, session, 3).await;

        let (replayed, resumed) = replay_page(&hub, session, seqs[2], Some(seqs[2]))
            .await
            .unwrap();

        assert!(resumed);
        assert!(replayed.is_empty());
    }

    #[tokio::test]
    async fn a_load_after_a_sequence_the_log_does_not_hold_replays_the_latest_page() {
        let store = Arc::new(MemoryStore::default());
        let hub = Hub::new(store.clone());
        let session = Uuid::new_v4();
        // Recorded before this session's own events, so the point is one the log never held for it — what a UI
        // resuming from a sequence the log has dropped says (#449).
        let dropped = record(&store, Uuid::new_v4(), 2).await;
        let seqs = record(&store, session, 4).await;

        let (replayed, resumed) = replay_page(&hub, session, seqs[3], Some(dropped[0]))
            .await
            .unwrap();

        assert!(!resumed);
        let replayed: Vec<i64> = replayed.iter().map(|(seq, _, _)| *seq).collect();
        assert_eq!(replayed, seqs);
    }

    #[tokio::test]
    async fn a_load_further_behind_than_a_page_replays_the_latest_page() {
        let store = Arc::new(MemoryStore::default());
        let hub = Hub::new(store.clone());
        let session = Uuid::new_v4();
        let seqs = record(&store, session, HISTORY_PAGE as usize + 2).await;

        let (replayed, resumed) = replay_page(&hub, session, *seqs.last().unwrap(), Some(seqs[0]))
            .await
            .unwrap();

        assert!(!resumed);
        assert_eq!(replayed.len() as i64, HISTORY_PAGE);
        assert_eq!(replayed[0].0, seqs[2]);
    }
    #[tokio::test]
    async fn the_pages_of_a_load_and_its_history_join_into_the_whole_log() {
        let store = Arc::new(MemoryStore::default());
        let hub = Hub::new(store.clone());
        let session = Uuid::new_v4();
        let seqs = record(&store, session, 2 * HISTORY_PAGE as usize + 5).await;
        record(&store, Uuid::new_v4(), 3).await;

        let (latest, resumed) = replay_page(&hub, session, *seqs.last().unwrap(), None)
            .await
            .unwrap();
        assert!(!resumed);
        let mut pages = vec![latest];
        // Older pages, as a UI scrolling back asks for them (`_sloppod/history`), until one says there's none before it.
        while let Some(before) = older_than(pages.last().unwrap()) {
            pages.push(
                hub.events_before(session, before, HISTORY_PAGE)
                    .await
                    .unwrap(),
            );
        }
        let joined: Vec<(i64, Value)> = pages
            .into_iter()
            .rev()
            .flatten()
            .map(|(seq, _, update)| (seq, update))
            .collect();
        let whole: Vec<(i64, Value)> = hub
            .events_after(session, 0, i64::MAX, i64::MAX)
            .await
            .unwrap()
            .into_iter()
            .map(|(seq, _, update)| (seq, update))
            .collect();
        assert_eq!(joined.len(), seqs.len());
        assert_eq!(joined, whole);
    }
}
