//! The runtime's MCP endpoint: tools for proposals, reached from session pods and identified by their pod's token.

use std::pin::Pin;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::{Stream, StreamExt};
use opentelemetry::KeyValue;
use opentelemetry::trace::SpanContext;
use serde_json::{Value, json};
use sloppod_contracts::{SessionContext, SessionRole};
use sloppod_protocol::api::{ProposalStatus, SessionKind};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::proposals::ProposalKinds;
use crate::tags::AgentTagging;
use crate::{AppState, db, history, proposals, reviews, subsessions, work};
use sloppod_base::api_error::{ApiError, failure_message};

pub use sloppod_state::mcp::ToolStreams;

/// Every protocol version the endpoint serves, newest first. The first is the stateless era (2026-07-28: every request
/// carries its version and client capabilities in `_meta`); the others are the era of `initialize`.
/// The versions sloppod serves, newest first: `[0]` is the stateless one, the rest are served with the handshake.
/// `2024-11-05` is still offered by clients, and its requests are the same 2025 shape ones. A handshake client asking
/// for a version that isn't here is answered with `[1]` — the newest of that era — rather than refused, which is what
/// the 2025 spec's lifecycle says a server does, and the client decides whether it can go on with it.
const SUPPORTED: [&str; 5] = [
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const STATELESS: &str = "2026-07-28";
const DEFAULT_LEGACY: &str = "2025-06-18";

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

const INSTRUCTIONS: &str = "sloppod's tools for this session: proposals of outward actions (a person reviews them before sloppod carries them out), questions to the user, what the session is granted, and, for work sessions, sub-sessions. Each tool says what it does.";

/// What the protocol layer needs of the session on the other end: its tools and the tool-list changes of #323. The
/// runtime implements it over the database; tests, over a list they set.
pub trait Session: Sync {
    /// The build, for `serverInfo`.
    fn version(&self) -> &str;
    /// The tools the session has now; an error says why it has none.
    fn tools(&self) -> impl Future<Output = Result<Vec<Value>, ApiError>> + Send;
    /// Runs a `tools/call`'s params and returns its result.
    fn call(&self, params: &Value) -> impl Future<Output = Value> + Send;
    /// Notes the list the client was given.
    fn listed(&self, tools: &[Value]);
    fn subscribe(&self) -> broadcast::Receiver<()>;
    /// Whether the client was given a list other than `tools`.
    fn stale(&self, tools: &[Value]) -> bool;
}

struct RuntimeSession<'a> {
    state: &'a AppState,
    id: Uuid,
    /// The agent's span that made the request, when it said (#487).
    agent: Option<SpanContext>,
}

impl Session for RuntimeSession<'_> {
    fn version(&self) -> &str {
        self.state
            .config
            .build
            .as_deref()
            .unwrap_or(env!("CARGO_PKG_VERSION"))
    }

    async fn tools(&self) -> Result<Vec<Value>, ApiError> {
        let row = session_kind(self.state, self.id).await?;
        Ok(tools(self.state, &row).await)
    }

    async fn call(&self, params: &Value) -> Value {
        call(self.state, self.id, self.agent.as_ref(), params).await
    }

    fn listed(&self, tools: &[Value]) {
        self.state.tool_streams.listed(self.id, tools);
    }

    fn subscribe(&self) -> broadcast::Receiver<()> {
        self.state.tool_streams.subscribe(self.id)
    }

    fn stale(&self, tools: &[Value]) -> bool {
        self.state.tool_streams.stale(self.id, tools)
    }
}

type Messages = Pin<Box<dyn Stream<Item = Value> + Send>>;

/// What a POST to `/mcp` is answered with.
pub enum Outcome {
    /// A notification, which gets no reply.
    Accepted,
    Reply(StatusCode, Value),
    /// The messages of a response that stays open.
    Listen(Messages),
}

fn rpc(id: Value, result: Result<Value, Value>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
    }
}

fn error(code: i64, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

fn unsupported_version(requested: &str) -> Value {
    json!({
        "code": -32022,
        "message": "Unsupported protocol version",
        "data": {"supported": SUPPORTED, "requested": requested},
    })
}

fn server_info(session: &impl Session) -> Value {
    json!({"name": "sloppod", "version": session.version()})
}

/// A result of the stateless era: it says it's complete, and who answered.
fn complete(session: &impl Session, mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"][META_SERVER_INFO] = server_info(session);
    result
}

/// Whether a request is of the stateless era: its `_meta` has the era's keys, or its header names the era, which
/// with no `_meta` is then an error. Any other request is of the era of `initialize`, whose later requests carry
/// neither.
fn stateless(params: &Value, headers: &Headers<'_>) -> bool {
    let meta = &params["_meta"];
    [META_VERSION, META_CAPABILITIES, META_CLIENT_INFO]
        .iter()
        .any(|key| meta.get(key).is_some())
        || headers.version == Some(STATELESS)
}

/// The standard headers of a POST to `/mcp` that the stateless era mirrors from the body, for the server to check
/// against it: what a proxy routing on a header sees must be what the server runs.
#[derive(Default, Clone, Copy)]
pub struct Headers<'a> {
    /// `MCP-Protocol-Version`
    pub version: Option<&'a str>,
    /// `Mcp-Method`
    pub method: Option<&'a str>,
    /// `Mcp-Name`, possibly in its Base64 sentinel form
    pub name: Option<&'a str>,
}

impl Headers<'_> {
    /// Says what's missing or doesn't match the body, as `HeaderMismatch` words it.
    ///
    /// What the real clients send, when this was written (Claude Code 2.1.310 and Codex 0.164.0, run against a
    /// logging MCP server): Claude probes `server/discover` first and, once that's answered, sends `mcp-method`,
    /// `mcp-protocol-version` and — for a `tools/call` — `mcp-name`, so it meets these checks; Codex starts with a
    /// 2025 `initialize` and stays in that era, whose requests it sends with `mcp-protocol-version` and no
    /// `Mcp-Method`. Neither sends these headers on `initialize` or on a 2025 request, and none of them is asked for
    /// one here: a request is only validated when it's of the stateless era.
    fn validate(&self, method: &str, params: &Value) -> Result<(), String> {
        let version = params["_meta"][META_VERSION].as_str().unwrap_or_default();
        match self.version {
            None => return Err("Header mismatch: MCP-Protocol-Version header is missing".into()),
            Some(header) if header != version => {
                return Err(format!(
                    "Header mismatch: MCP-Protocol-Version header value '{header}' does not match body value '{version}'"
                ));
            }
            Some(_) => {}
        }
        match self.method {
            None => return Err("Header mismatch: Mcp-Method header is missing".into()),
            Some(header) if header != method => {
                return Err(format!(
                    "Header mismatch: Mcp-Method header value '{header}' does not match body value '{method}'"
                ));
            }
            Some(_) => {}
        }
        if method == "tools/call" {
            let name = params["name"].as_str().unwrap_or_default();
            let Some(header) = self.name else {
                return Err("Header mismatch: Mcp-Name header is missing".into());
            };
            let decoded = decode_name(header)
                .ok_or("Header mismatch: Mcp-Name header is not valid Base64 of UTF-8")?;
            if decoded != name {
                return Err(format!(
                    "Header mismatch: Mcp-Name header value '{decoded}' does not match body value '{name}'"
                ));
            }
        }
        Ok(())
    }
}

/// A header value that may carry the `=?base64?...?=` sentinel for a name that isn't plain ASCII.
fn decode_name(header: &str) -> Option<String> {
    use base64::Engine;
    match header
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    {
        Some(encoded) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()?;
            String::from_utf8(bytes).ok()
        }
        None => Some(header.to_owned()),
    }
}

/// Answers one JSON-RPC message of a POST to `/mcp`.
pub async fn serve(session: &impl Session, message: Value, headers: &Headers<'_>) -> Outcome {
    let Some(id) = message.get("id").cloned() else {
        return Outcome::Accepted;
    };
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    if method != "initialize" && stateless(params, headers) {
        return serve_stateless(session, id, method, params, headers).await;
    }
    let result = match method {
        "initialize" => {
            // A version it doesn't serve gets its newest of the era instead, and the client decides whether it can go on.
            let requested = params["protocolVersion"].as_str().unwrap_or(DEFAULT_LEGACY);
            let version = SUPPORTED[1..]
                .iter()
                .find(|v| **v == requested)
                .unwrap_or(&SUPPORTED[1]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": server_info(session),
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => list_tools(session).await,
        "tools/call" => Ok(session.call(params).await),
        _ => Err(error(-32601, format!("{method} is not supported"))),
    };
    Outcome::Reply(StatusCode::OK, rpc(id, result))
}

async fn list_tools(session: &impl Session) -> Result<Value, Value> {
    match session.tools().await {
        Ok(tools) => {
            session.listed(&tools);
            Ok(json!({"tools": tools}))
        }
        Err(e) => Err(e.rpc()),
    }
}

async fn serve_stateless(
    session: &impl Session,
    id: Value,
    method: &str,
    params: &Value,
    headers: &Headers<'_>,
) -> Outcome {
    let meta = &params["_meta"];
    let refuse = |status, error| Outcome::Reply(status, rpc(id.clone(), Err(error)));
    match meta[META_VERSION].as_str() {
        Some(STATELESS) => {}
        Some(other) => {
            return refuse(StatusCode::BAD_REQUEST, unsupported_version(other));
        }
        None => {
            return refuse(
                StatusCode::BAD_REQUEST,
                error(-32602, format!("_meta.{META_VERSION} is required")),
            );
        }
    }
    if !meta[META_CAPABILITIES].is_object() {
        return refuse(
            StatusCode::BAD_REQUEST,
            error(-32602, format!("_meta.{META_CAPABILITIES} is required")),
        );
    }
    if let Err(mismatch) = headers.validate(method, params) {
        return refuse(StatusCode::BAD_REQUEST, error(-32020, mismatch));
    }
    let result = match method {
        "server/discover" => Ok(json!({
            "supportedVersions": SUPPORTED,
            "capabilities": {"tools": {"listChanged": true}},
            "instructions": INSTRUCTIONS,
        })),
        "tools/list" => list_tools(session).await,
        "tools/call" => Ok(session.call(params).await),
        "subscriptions/listen" => return Outcome::Listen(listen(session, id, params).await),
        _ => {
            return refuse(
                StatusCode::NOT_FOUND,
                error(-32601, format!("{method} is not supported")),
            );
        }
    };
    Outcome::Reply(
        StatusCode::OK,
        rpc(id, result.map(|result| complete(session, result))),
    )
}

/// `subscriptions/listen`: acknowledges, then sends what the request asked to hear of, each tagged with the request's
/// id. Only tool-list changes exist here.
async fn listen(session: &impl Session, id: Value, params: &Value) -> Messages {
    let tools_changed = params["notifications"]["toolsListChanged"] == json!(true);
    let granted = if tools_changed {
        json!({"toolsListChanged": true})
    } else {
        json!({})
    };
    let acknowledged = json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": {"notifications": granted},
    });
    let notices = if tools_changed {
        tool_notices(session).await
    } else {
        Box::pin(futures::stream::pending())
    };
    let messages = futures::stream::once(std::future::ready(acknowledged)).chain(notices);
    Box::pin(messages.map(move |mut message| {
        message["params"]["_meta"][META_SUBSCRIPTION] = id.clone();
        message
    }))
}

/// The `notifications/tools/list_changed` for the session's client: one at once if it missed a change, and one for
/// each after.
async fn tool_notices(session: &impl Session) -> Messages {
    // Subscribed before it's checked, so a change in between is either sent on the stream or found stale here.
    let changed = session.subscribe();
    let missed = session.stale(&session.tools().await.unwrap_or_default());
    let notice = || json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
    let notices = futures::stream::unfold(changed, move |mut changed| async move {
        // A lagged receiver missed only repeats of the same notice.
        if let Err(broadcast::error::RecvError::Closed) = changed.recv().await {
            return None;
        }
        Some((notice(), changed))
    });
    Box::pin(futures::stream::iter(missed.then(notice)).chain(notices))
}

fn sse(messages: Messages) -> Response {
    let events = messages.map(|message| {
        Ok::<_, std::convert::Infallible>(
            Event::default().event("message").data(message.to_string()),
        )
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

pub async fn handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let Some(id) = crate::identity::calling_session(&state, &headers).await else {
        return (StatusCode::FORBIDDEN, "not a session pod").into_response();
    };
    // In its header, as Claude Code sends it, or where MCP reserves it in the message.
    let agent = crate::traces::from_headers(&headers).or_else(|| {
        message["params"]["_meta"]["traceparent"]
            .as_str()
            .and_then(crate::traces::remote)
    });
    if let Some(agent) = &agent {
        state.traces.agent_seen(id, agent);
    }
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let headers = Headers {
        version: header("mcp-protocol-version"),
        method: header("mcp-method"),
        name: header("mcp-name"),
    };
    let session = RuntimeSession {
        state: &state,
        id,
        agent,
    };
    match serve(&session, message, &headers).await {
        Outcome::Accepted => StatusCode::ACCEPTED.into_response(),
        Outcome::Reply(status, body) => (status, Json(body)).into_response(),
        Outcome::Listen(messages) => sse(messages),
    }
}

/// Sends `notifications/tools/list_changed` to the session's agent when its tools are no longer the ones it was
/// given, e.g. after a grant change (#323). Its client then lists them again. Its stream may be open on another
/// replica, which is told too (ADR 38).
pub async fn tools_changed(state: &AppState, session: Uuid) {
    state
        .fanout
        .send(sloppod_db::fanout::Signal::Tools { session });
    tools_changed_here(state, session).await;
}

/// What [`tools_changed`] does for the streams open on this replica.
pub async fn tools_changed_here(state: &AppState, session: Uuid) {
    // Nothing here to tell: its agent's stream is on another replica, or none.
    if !state.tool_streams.knows(session) {
        return;
    }
    let tools = current_tools(state, session).await;
    if state.tool_streams.changed(session, &tools) {
        tracing::info!(%session, "told the agent its tools changed");
    }
}

/// The tools the session has now; none if it can't act.
async fn current_tools(state: &AppState, session: Uuid) -> Vec<Value> {
    match session_kind(state, session).await {
        Ok(row) => tools(state, &row).await,
        Err(_) => Vec::new(),
    }
}

/// `GET /mcp`: the stream the server sends the agent's MCP client notifications on (MCP's streamable HTTP until
/// 2026-07-28, whose clients listen with `subscriptions/listen` instead). The only one sent is
/// `notifications/tools/list_changed`.
pub async fn stream(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    let Some(id) = crate::identity::calling_session(&state, &headers).await else {
        return (StatusCode::FORBIDDEN, "not a session pod").into_response();
    };
    let open = state.connections.mcp_streams.open();
    let notices = tool_notices(&RuntimeSession {
        state: &state,
        id,
        agent: None,
    })
    .await;
    // Counted for as long as the stream is.
    sse(Box::pin(notices.inspect(move |_| {
        let _ = &open;
    })))
}

/// Which tools a session gets depends on its kind, so a session that can't be loaded gets none.
async fn session_kind(state: &AppState, session: Uuid) -> Result<db::SessionRow, ApiError> {
    let row = db::get_session(&state.db, session)
        .await?
        .ok_or_else(|| ApiError::not_found("this session no longer exists"))?;
    match row.not_acting() {
        None => Ok(row),
        Some(why) => Err(ApiError::conflict(format!(
            "this session is {why}, so it has no tools"
        ))),
    }
}

const LIST_GRANTS: &str = "list_grants";

fn list_grants() -> Value {
    json!({
        "name": LIST_GRANTS,
        "description": "List what this session is granted: the repositories it can read and push to, the APIs it can call and the hosts it can reach.",
        "inputSchema": {"type": "object", "properties": {}},
    })
}

/// A review session's tools (ADR 24): it reports its verdict, and proposes nothing.
fn review_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "submit_review",
            "description": "Submit your review of the change you were asked to review. This is how each round ends; nobody reads chat replies.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "verdict": {"type": "string", "enum": ["pass", "changes"], "description": "`changes` when a p0 or p1 should be fixed before a human looks, `pass` otherwise (p2s alone are a pass); never `pass` with a p0"},
                    "summary": {"type": "string", "description": "Two to four sentences on what the change does and how, and what merging it sets off where you read evidence of it. No verdict, and not a list of the findings"},
                    "findings": {
                        "type": "array",
                        "description": "What should change, one point each; required with `changes`, empty when nothing is worth flagging",
                        "items": {
                            "type": "object",
                            "properties": {
                                "severity": {"type": "string", "enum": ["p0", "p1", "p2"], "description": "By what it costs whom it reaches, as your instructions say. p0: users will hit it, and it loses data, opens a hole or breaks what the change is for. p1: a defect plausible in normal use. p2: optional, including rare edge cases that cost little"},
                                "category": {"type": "string", "enum": ["correctness", "security", "performance", "reliability", "maintainability", "tests"], "description": "What the fix is really about. correctness: wrong behaviour or a broken contract. security: exposure, injection, secrets, unsafe defaults, data loss. performance: cost in time, memory or calls. reliability: error handling, retries, timeouts, concurrency, leaks. maintainability: structure, naming, clarity, stale docs. tests: a test the change needs or one that's wrong"},
                                "title": {"type": "string", "description": "One line, under 80 characters"},
                                "explanation": {"type": "string", "description": "Under what inputs or state it bites, and why it matters"},
                                "path": {"type": "string", "description": "File it's about, relative to the repository root"},
                                "line": {"type": "integer", "description": "Line in the file at the reviewed commit"},
                                "end_line": {"type": "integer", "description": "Last line of the range, when it covers more than one"},
                                "suggested_fix": {"type": "string", "description": "The concrete change to make"},
                                "prior": {"type": "string", "description": "In a later round: the id of the earlier finding this one reports again. Omit for a new finding"},
                            },
                            "required": ["severity", "category", "title", "explanation"],
                        },
                    },
                    "resolved": {"type": "array", "items": {"type": "string"}, "description": "In a later round: ids of the earlier findings that no longer hold"},
                },
                "required": ["verdict", "summary"],
            },
        }),
        list_grants(),
    ]
}

const HIGHLIGHT: &str = "highlight";
const COPY_TO_CLIPBOARD: &str = "copy_to_clipboard";
const RETRACT_CLIPBOARD: &str = "retract_clipboard";
const SHOW_USER: &str = "show_user";
const RETRACT_SHOWN: &str = "retract_shown";
const RETRACT_HIGHLIGHT: &str = "retract_highlight";
const WITHDRAW_QUESTION: &str = "withdraw_question";
const NAME_SESSION: &str = "name_session";
const SET_STATUS: &str = "set_status";
const FINISH_SESSION: &str = "finish_session";
const ADD_TAG: &str = "add_tag";
const REMOVE_TAG: &str = "remove_tag";

/// Whether a session has `highlight`: only one the user talks to, so not a sub-session, whose report reaches its
/// parent (ADR 27), nor a reviewer.
fn highlight_offered(role: &SessionRole) -> bool {
    matches!(role, SessionRole::Work)
}

async fn tools(state: &AppState, row: &db::SessionRow) -> Vec<Value> {
    // The user's endpoint models a child can run on (#461), by the names `spawn_session` takes.
    let models: Vec<String> = match row.kind {
        SessionKind::Work => state
            .providers
            .offered(&row.owner)
            .await
            .into_iter()
            .map(|m| m.name)
            .collect(),
        _ => Vec::new(),
    };
    let mut tools = listed(
        &state.proposals,
        row.kind,
        &row.context(),
        row.custom_title,
        &models,
        state.semantic.is_some(),
    );
    if crate::secrets::offered(&row.context()) {
        tools.extend(crate::secrets::tools(&state.sealers));
    }
    // Where session pods are resized (ADR 39).
    if row.kind == SessionKind::Work
        && sloppod_lifecycle::resize::resized(&state.config, row.kind).is_some()
    {
        tools.push(crate::moves::tool());
    }
    // Only the session an autopilot run started to write its digest (#137).
    if row.kind == SessionKind::Work
        && matches!(
            crate::autopilot::digest::run_of(&state.db, row.id).await,
            Ok(Some(_))
        )
    {
        tools.push(crate::autopilot::digest::tool());
    }
    tools
}

/// The tools a session of `kind` gets, given the endpoint models `spawn_session` names, and whether
/// search matches related wording.
pub(crate) fn listed(
    proposals: &ProposalKinds,
    kind: SessionKind,
    context: &SessionContext,
    custom_title: bool,
    models: &[String],
    related: bool,
) -> Vec<Value> {
    match kind {
        SessionKind::Review => return review_tools(),
        SessionKind::Utility => return Vec::new(),
        SessionKind::Work => {}
    }
    let mut tools: Vec<Value> = proposals
        .tools()
        .into_iter()
        // The tag tools propose only for a tag with instructions or a new one; they're listed below, as tools of their own.
        .filter(|t| t.name != ADD_TAG && t.name != REMOVE_TAG && t.name != proposals::NEW_TAG_TOOL)
        // Publishing freezes the file first, so `propose_publish` is listed below, as a tool of its own.
        .filter(|t| t.name != crate::publications::KIND_TOOL)
        .filter(|t| work::agent::shown(context, &t.name))
        .map(|t| json!({"name": t.name, "description": t.description, "inputSchema": t.input_schema}))
        .collect();
    tools.push(list_grants());
    tools.push(json!({
        "name": "get_proposal",
        "description": "Check the status of a proposal you made: in_review (another model is reviewing it), changes_requested (by that review, or held after a push), pending (waiting for a human), approved, rejected (with the reviewer's reason), withdrawn, executed (with the result, e.g. the PR URL) or failed.",
        "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
    }));
    tools.push(json!({
        "name": "withdraw_proposal",
        "description": "Withdraw a proposal of yours that hasn't been decided yet, as soon as later work makes it stale: it's wrong, you took another approach or proposed a replacement, the change landed another way, or you dropped the plan. Not for more commits on a proposed branch, which the proposal follows. Nothing it proposed is carried out, and it's no longer shown to the reviewer.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "reason": {"type": "string", "description": "Why, kept with the proposal"},
            },
            "required": ["id"],
        },
    }));
    tools.push(json!({
        "name": "ask_user",
        "description": "Ask the user one to four multiple-choice questions without waiting for them: the questions are shown in their client, this returns at once, and their answer arrives later as a message starting \"sloppod: the user answered your question\", or \"sloppod: the user dismissed your question without answering it\" if they close it. An open question survives a runtime restart. Carry on with work that doesn't depend on it meanwhile.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string", "description": "The question, ending with a question mark"},
                            "header": {"type": "string", "description": "A short label for it, e.g. \"Auth method\""},
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": {"type": "string"},
                                        "description": {"type": "string", "description": "What choosing it means"},
                                    },
                                    "required": ["label"],
                                },
                            },
                            "multi_select": {"type": "boolean", "default": false},
                        },
                        "required": ["question", "options"],
                    },
                },
            },
            "required": ["questions"],
        },
    }));
    // A sub-session's too: its files are its parent's user's to see (ADR 34).
    tools.push(show_user_tool());
    tools.push(retract_shown_tool());
    tools.push(crate::publications::tool());
    // Only a session the user talks to: a sub-session's report goes to its parent, which highlights what they need
    // (ADR 27).
    if highlight_offered(&context.role) {
        tools.push(highlight_tool());
        tools.push(retract_highlight_tool());
        tools.push(copy_to_clipboard_tool());
        tools.push(retract_clipboard_tool());
    }
    // A sub-session's `report_done` says it's done, to its parent; a reviewer's verdict ends its round.
    if matches!(context.role, SessionRole::Work) {
        tools.push(finish_session_tool());
    }
    // A title someone chose stays theirs.
    if !custom_title {
        tools.push(name_session_tool());
    }
    tools.push(set_status_tool());
    tools.push(withdraw_question_tool());
    tools.push(tag_tool(ADD_TAG, "Tag this session with one of the user's tags, labels they find sessions by (UI work, say, once you know the session is about it). The name is matched to theirs without regard to case; prefer one of theirs that fits. A name that matches none of theirs is a proposal to create that tag, only a name, and put it on this session, which the user decides; the reply lists their tags, so if you meant one of those, withdraw the proposal and add that one. You can't change what a tag means (its rules or instructions). The user sees the tag in the session and can take it off. A tag that carries instructions changes what you're told, so adding it is a proposal the user decides, and its instructions reach you from your next start."));
    tools.push(tag_tool(REMOVE_TAG, "Take one of the user's tags off this session, e.g. when the work turned out not to be about it. Taking off one that carries instructions is a proposal the user decides."));
    tools.push(json!({
        "name": "request_review",
        "description": "Ask for the next review round once your proposal is the version you mean: after a review asked for changes (to it, or to a branch from `request_code_review`) and you've met its findings by a fix, by narrowing the change or its claims, or by a reply; or after a push to a reviewed proposal waiting for the user, which holds it from them until you call this. It's re-pinned to your branch's new head; after the last round it goes to the user unreviewed. During a round, a pull request's `update` alone applies at once, and that round sends it back to you.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "update": {"type": "object", "description": "A new title or description when they no longer describe the change: {title?, body?} for a pull request, {pull_requests: [{title?, body?}]} by position for a stack, {title?, summary?} for a report, {focus} for a code review. What's proposed (repository, branches) can't change; withdraw and propose again for that"},
                "replies": {"type": "string", "description": "By finding id: why one doesn't apply or isn't worth fixing here, or how you met it otherwise"},
            },
            "required": ["id"],
        },
    }));
    tools.extend(subsessions::tools(
        models,
        crate::capabilities::holds(context, &crate::capabilities::Part::Spawn),
    ));
    // A session always has its own history to read; the others' need the grant (#506).
    tools.extend(history::tools(
        crate::capabilities::holds(context, &crate::capabilities::Part::History),
        related,
    ));
    tools.extend(crate::board::tools(context));
    tools.extend(work::agent::tools(context));
    tools.extend(crate::waits::tools(&context.role));
    tools
}

/// Every tool as sessions are given it, for telemetry to name its version (#564): a work session's with every grant
/// that adds or words one, a sub-session's with none, and a reviewer's, without endpoint models and with one, each
/// once.
pub(crate) fn tool_texts(proposals: &ProposalKinds) -> Vec<String> {
    let sessions = crate::texts::sample_sessions();
    let mut tools: Vec<String> = sessions
        .iter()
        .flat_map(|(kind, context)| {
            // Without endpoint models and with one, which `spawn_session` words differently, and with search matching
            // related wording and without, which `sessions_search` does.
            [Vec::new(), vec!["model (endpoint)".to_owned()]]
                .into_iter()
                .flat_map(|models| [false, true].map(|related| (models.clone(), related)))
                .flat_map(|(models, related)| {
                    listed(proposals, *kind, context, false, &models, related)
                })
        })
        .map(|tool| tool.to_string())
        .chain([
            crate::autopilot::digest::tool().to_string(),
            crate::moves::tool().to_string(),
        ])
        .chain(
            crate::secrets::tools(&crate::secrets::Sealers::builtin())
                .iter()
                .map(Value::to_string),
        )
        .collect();
    tools.sort();
    tools.dedup();
    tools
}

/// Every tool a work session with every grant gets at most: with an endpoint model, search that matches related
/// wording, the secret tools, `request_memory` and an autopilot run's digest. Its size is budgeted (#447).
#[cfg(test)]
pub(crate) fn full_tools(proposals: &ProposalKinds) -> Vec<Value> {
    let (kind, context) = crate::texts::sample_sessions().swap_remove(0);
    let mut tools = listed(
        proposals,
        kind,
        &context,
        false,
        &["model (endpoint)".to_owned()],
        true,
    );
    tools.extend(crate::secrets::tools(&crate::secrets::Sealers::builtin()));
    tools.push(crate::moves::tool());
    tools.push(crate::autopilot::digest::tool());
    tools
}

/// What the agent may highlight at most, in characters: a highlight is read in a list, not as a document.
const HIGHLIGHT_LIMIT: usize = 2000;

fn highlight_tool() -> Value {
    json!({
        "name": HIGHLIGHT,
        "description": "Put something in front of the user that would otherwise get lost, that they'd want to find again without reading the whole conversation: something they have to do that isn't a decision and nothing else shows them, a serious finding they didn't ask about (a security hole, a leaked secret: highlight it, don't only mention it in a reply), or the answer to what they asked once other work has buried it (in a session about one thing, your last reply is the answer). It shows in the chat where you call it, as a highlighted card like a message of yours, so don't also write its content in a reply: a reply around it adds only what isn't in it. It's also in the session's \"for you\" list, where each stays until they mark it seen, and the session counts as waiting on them meanwhile. Marking one seen starts no turn; you hear which of your highlights were marked seen with your next turn. Read out of context: say what it answers, lead with the conclusion, keep it to a few lines, link what it refers to. Highlight each thing once; if it changes, highlight the new state. Not for progress, plans, a summary of finished work, or a proposal or question, which waits in their list by itself (not even to say the work is ready for review).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "What the user should see, in Markdown, a few lines"},
            },
            "required": ["text"],
        },
    })
}

/// What the agent may offer to copy at most, in characters: a command or a value, not a file.
const CLIPBOARD_LIMIT: usize = 20_000;

fn copy_to_clipboard_tool() -> Value {
    json!({
        "name": COPY_TO_CLIPBOARD,
        "description": "Give the user text to copy: it shows in the chat as a card with the text and a Copy button that puts it on their clipboard (a browser lets only the user's click do that, so nothing is copied until they click). For something they'll paste elsewhere: a command for them to run, a value for a form or a config file, a snippet. Not for something to read: write that in a reply. The card stays in the chat, to copy again later; nothing waits on it and you aren't told whether they copied it. If it turns out wrong, take it back with `retract_clipboard`.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "Exactly what's copied, as it's to be pasted"},
                "label": {"type": "string", "description": "What it is, a few words, e.g. \"Command to add the credential\""},
            },
            "required": ["text"],
        },
    })
}

fn show_user_tool() -> Value {
    json!({
        "name": SHOW_USER,
        "description": "Show the user a file from your workspace (a screenshot, a chart, a page you built) or a port you serve, as a card in the chat; a PNG, JPEG, GIF or WebP image shows inline, an STL, OBJ or 3MF model inline in a 3D viewer, the rest open beside the chat. A file is read now (a missing one is refused) and again whenever they open it while this session runs; a copy up to 25 MB stays for when the session is parked. Only that one file is served, so make an HTML page self-contained, or serve a site on a port. Showing it again updates its record. Nothing waits on it; `retract_shown` takes it back.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file: absolute under /workspace, or relative to your working directory"},
                "port": {"type": "integer", "description": "Instead of `path`: a port your server listens on"},
                "title": {"type": "string", "description": "A few words the card shows instead of the name"},
                "publish": {"type": "boolean", "description": "Also propose publishing the file at a public link, as a single file (a page with a preview image needs `propose_publish {site: true}`, whose description says what its head needs); only when the user wants it shared"},
            },
        },
    })
}

fn retract_shown_tool() -> Value {
    json!({
        "name": RETRACT_SHOWN,
        "description": "Take back what you showed with `show_user` that turned out wrong or no longer matters, saying why. Its card stays in the chat, muted, with \"Retracted: <reason>\", and it can't be opened from it any more. Showing it again makes a new card.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "The shown id, from `show_user`'s result"},
                "reason": {"type": "string", "description": "Why, shown to the user"},
            },
            "required": ["id", "reason"],
        },
    })
}

fn retract_clipboard_tool() -> Value {
    json!({
        "name": RETRACT_CLIPBOARD,
        "description": "Take back text you gave the user to copy with `copy_to_clipboard` that turned out wrong or no longer applies, saying why. Its card stays in the chat, muted, with \"Retracted: <reason>\", and can't be copied any more. If it changed, retract it and offer the new text.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "The card's id, from `copy_to_clipboard`'s result"},
                "reason": {"type": "string", "description": "Why it no longer applies, a line; the user sees it"},
            },
            "required": ["id", "reason"],
        },
    })
}

fn retract_highlight_tool() -> Value {
    json!({
        "name": RETRACT_HIGHLIGHT,
        "description": "Take back a highlight of yours that turned out wrong or no longer applies, saying why. It leaves the user's \"for you\" list and stops counting as waiting on them; its card stays in the chat, muted, with \"Retracted: <reason>\". Only while the user hasn't marked it seen: after that it's an error that says so (say what changed in a reply instead). If it changed, retract it and highlight the new state.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "The highlight's id, from `highlight`'s result"},
                "reason": {"type": "string", "description": "Why it no longer applies, a line; the user sees it"},
            },
            "required": ["id", "reason"],
        },
    })
}

fn withdraw_question_tool() -> Value {
    json!({
        "name": WITHDRAW_QUESTION,
        "description": "Take back a question you asked with `ask_user` that no longer applies, because the user answered it in the chat or you decided otherwise, saying why. The question closes for the user and stops counting as waiting; the chat says \"Withdrawn: <reason>\". Nothing is sent to you.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "The question's id, from `ask_user`'s result"},
                "reason": {"type": "string", "description": "Why it no longer applies, a line; the user sees it"},
            },
            "required": ["id", "reason"],
        },
    })
}

/// How long a finished session's summary may be, in characters: it's read in the list of done sessions.
const FINISH_LIMIT: usize = 1000;

fn finish_session_tool() -> Value {
    json!({
        "name": FINISH_SESSION,
        "description": "Declare this session done, once its work is finished and written down (the work graph, memory, a handoff where it's needed): for a session whose work isn't a pull request (research, a question, planning, a review), or one whose pull requests are all proposed. A session whose work is an answer (a question, a discussion) is done once it's answered: call this, then write the answer as your turn's last message, rather than waiting to hear whether the user has more. It doesn't park the session there and then: it settles, parked and listed under Done with your summary, once every pull request it opened has merged or closed, nothing of yours waits on review or the user (no proposal in review, pending or approved, no open highlight or question), and it has been quiet for a minute. Anything that reaches you after (a message, news, the user writing) takes it back, as does waking the session: call it again once you've dealt with that. Its work-graph links count as finished once it settles, so don't call it to leave work unfinished: hand that back with `wrap_up`, or unlink.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "summary": {"type": "string", "description": "What was done, and what needs the user, if anything, in a line or two: their list of done sessions and their dashboard show it"},
            },
            "required": ["summary"],
        },
    })
}

async fn finish_session(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let summary = finish_summary(arguments)?;
    // A session waiting on something isn't done, and wouldn't settle (#72).
    let open = sloppod_db::waits::open(&state.db, session)
        .await
        .map_err(failure_message)?;
    if !open.is_empty() {
        let ids: Vec<String> = open.iter().map(|w| w.id.to_string()).collect();
        return Err(format!(
            "this session has open waits ({}), and doesn't settle while it waits: `stop_waiting` the ones you no longer need, or leave them and don't finish yet",
            ids.join(", ")
        ));
    }
    db::set_finished(&state.db, session, Some(summary))
        .await
        .map_err(failure_message)?;
    state.hub.broadcast_session(session).await;
    Ok("Noted: the session settles once it has been quiet for a minute, with every pull request it opened merged or closed and nothing of yours waiting on review or the user. Anything that reaches you before then takes this back.".into())
}

fn finish_summary(arguments: &Value) -> Result<&str, String> {
    let summary = arguments["summary"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("give a `summary` of what the session did")?;
    if summary.chars().count() > FINISH_LIMIT {
        return Err(format!(
            "keep the summary under {FINISH_LIMIT} characters: it's read in a list"
        ));
    }
    Ok(summary)
}

/// How long a session's name may be, in characters: it's read in the session list.
pub(crate) const NAME_LIMIT: usize = 80;

fn name_session_tool() -> Value {
    json!({
        "name": NAME_SESSION,
        "description": "Name this session for the user's session list. Call it once you've established what the session is about, which is rarely from the first message alone: after you've looked around and know the task. Call it again if the work turns into something else. A few words naming the task, in the user's language, not a sentence.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "The name, one line, under 80 characters"},
            },
            "required": ["title"],
        },
    })
}

fn tag_tool(name: &str, description: &str) -> Value {
    let mut tool = json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The tag's name, as in the user's list of tags"},
            },
            "required": ["name"],
        },
    });
    if name == ADD_TAG {
        tool["inputSchema"]["properties"]["reason"] = json!({
            "type": "string",
            "description": "Why the session needs a new tag, shown to the user with the proposal to create it; unused for one of their tags",
        });
    }
    tool
}

fn text(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

async fn call(
    state: &AppState,
    session: Uuid,
    agent: Option<&SpanContext>,
    params: &Value,
) -> Value {
    let started = std::time::Instant::now();
    let name = params["name"].as_str().unwrap_or_default();
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    // A name the session wasn't given is counted as `other`, so names an agent makes up can't grow the count's series.
    let (counted, outcome, reply) = match session_kind(state, session).await {
        Err(e) => ("other", "no_session", text(e.message, true)),
        Ok(row) if !tools(state, &row).await.iter().any(|t| t["name"] == name) => (
            "other",
            "unlisted",
            text(format!("{name} isn't one of this session's tools"), true),
        ),
        Ok(row) => match run(state, session, agent, &row, name, arguments).await {
            Ok(message) => (name, "ok", text(message, false)),
            Err(e) => (name, "error", text(e, true)),
        },
    };
    state.events.emit(
        session,
        crate::events::tool_called(counted, outcome, started.elapsed()),
    );
    reply
}

/// Runs `name`, one of the session's tools.
async fn run(
    state: &AppState,
    session: Uuid,
    agent: Option<&SpanContext>,
    row: &db::SessionRow,
    name: &str,
    arguments: Value,
) -> Result<String, String> {
    match name {
        "submit_review" => reviews::submit(state, session, &arguments).await,
        "request_review" => reviews::request(state, session, &arguments).await,
        "ask_user" => ask_user(state, session, &arguments).await,
        HIGHLIGHT => highlight(state, session, &arguments).await,
        RETRACT_HIGHLIGHT => retract_highlight(state, session, &arguments).await,
        COPY_TO_CLIPBOARD => copy_to_clipboard(&arguments),
        RETRACT_CLIPBOARD => retract_clipboard(state, session, &arguments).await,
        SHOW_USER => show_user(state, row, agent, &arguments).await,
        crate::publications::TOOL => propose_publish(state, row, agent, &arguments).await,
        RETRACT_SHOWN => retract_shown(state, session, &arguments).await,
        WITHDRAW_QUESTION => withdraw_question(state, session, &arguments).await,
        crate::secrets::REQUEST => crate::secrets::request(state, row, &arguments).await,
        crate::secrets::WITHDRAW => crate::secrets::withdraw(state, session, &arguments).await,
        NAME_SESSION => name_session(state, session, &arguments).await,
        crate::moves::REQUEST_MEMORY => crate::moves::request(state, row, &arguments).await,
        SET_STATUS => set_status(state, session, &arguments).await,
        FINISH_SESSION => finish_session(state, session, &arguments).await,
        crate::autopilot::digest::WRITE => {
            crate::autopilot::digest::write(&state.db, session, &arguments).await
        }
        ADD_TAG | REMOVE_TAG => tag_session(state, row, agent, name, &arguments).await,
        LIST_GRANTS => list_grants_text(state, session).await,
        "get_proposal" => get_proposal(state, session, &arguments).await,
        "withdraw_proposal" => withdraw_proposal(state, session, &arguments).await,
        "spawn_session" => subsessions::spawn(state, session, agent, &arguments).await,
        "list_sessions" => subsessions::list(state, session, &arguments).await,
        "message_session" => subsessions::message(state, session, &arguments).await,
        "park_session" => subsessions::park(state, session, &arguments).await,
        history::LIST | history::SEARCH | history::READ => {
            history::call(&state.db, state.semantic.as_deref(), row, name, &arguments).await
        }
        work::agent::UPDATE if work::agent::adds_unattended(&arguments) => {
            add_unattended(state, session, agent, row, &arguments).await
        }
        work::agent::LIST | work::agent::UPDATE => {
            let result = work::agent::call(&state.db, &row.context(), name, &arguments).await;
            if result.is_ok()
                && let Some(item) = work::agent::linked_itself(&row.context(), &arguments)
                && let Err(e) = crate::board::session_linked(&state.db, &state.hub, row, item).await
            {
                tracing::warn!(%session, error = ?e, "posting a session's item on the board");
            }
            if result.is_ok()
                && arguments["action"] == "edit_item"
                && let Some(item) = arguments["item"].as_str().and_then(|i| i.parse().ok())
            {
                proposals::withdraw_stale_marks(state, item).await;
            }
            result
        }
        crate::waits::WAIT_FOR | crate::waits::STOP_WAITING | crate::waits::LIST_WAITS => {
            crate::waits::call(state, row, name, &arguments).await
        }
        crate::board::POST_PLAN | crate::board::WITHDRAW_PLAN | crate::board::SEARCH_BOARD => {
            crate::board::call(&state.db, &state.hub, row, name, &arguments).await
        }
        _ => propose(state, session, agent, name, arguments).await,
    }
}

async fn highlight(state: &AppState, session: Uuid, arguments: &Value) -> Result<String, String> {
    let text = arguments["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("give the `text` to highlight")?;
    if text.chars().count() > HIGHLIGHT_LIMIT {
        return Err(format!(
            "a highlight is read in a list: keep it under {HIGHLIGHT_LIMIT} characters and leave the details in the chat"
        ));
    }
    let row = db::insert_highlight(&state.db, session, text)
        .await
        .map_err(failure_message)?;
    state.hub.broadcast_highlight(&row.to_api());
    // The id is what ties the agent's tool call to the highlight: its result is in the transcript under the call, where
    // the UI reads it, since the call itself doesn't carry the agent's tool call id.
    Ok(format!(
        "Highlighted (highlight {}). It stays in the user's list until they mark it seen; nothing waits on it.",
        row.id
    ))
}

/// Nothing to keep: the UI draws the card from the call's own input, which the transcript keeps. The id in the result
/// is what a `retract_clipboard` call names, and what ties it to the card, as for highlights.
fn copy_to_clipboard(arguments: &Value) -> Result<String, String> {
    let text = arguments["text"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .ok_or("give the `text` to copy")?;
    if text.chars().count() > CLIPBOARD_LIMIT {
        return Err(format!(
            "keep what's copied under {CLIPBOARD_LIMIT} characters; a longer text belongs in a file or a pull request"
        ));
    }
    if arguments.get("label").is_some_and(|l| !l.is_string()) {
        return Err("`label` is a few words of text".into());
    }
    Ok(format!(
        "Shown to the user as a card with a Copy button (clip {}); it stays in the chat. Nothing waits on it.",
        Uuid::new_v4()
    ))
}

async fn show_user(
    state: &AppState,
    row: &db::SessionRow,
    agent: Option<&SpanContext>,
    arguments: &Value,
) -> Result<String, String> {
    let path = match arguments.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if p.trim().is_empty() => None,
        Some(Value::String(p)) => Some(p.as_str()),
        Some(_) => return Err("`path` is the file's path, as text".into()),
    };
    let port = match arguments.get("port") {
        None | Some(Value::Null) => None,
        Some(port) => Some(
            port.as_u64()
                .or_else(|| port.as_str().and_then(|p| p.trim().parse().ok()))
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p != 0)
                .ok_or("`port` is a port number, 1 to 65535")?,
        ),
    };
    let title = match arguments.get("title") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if t.trim().is_empty() => None,
        Some(Value::String(t)) if t.chars().count() <= 200 => Some(t.trim()),
        Some(_) => return Err("`title` is a few words of text".into()),
    };
    let publish = match arguments.get("publish") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(publish)) => *publish,
        Some(_) => return Err("`publish` is true or false".into()),
    };
    let shown = crate::shown::Shown::of(state);
    match (path, port) {
        (Some(path), None) if publish => {
            let (id, answer) = shown.show_file(row, path, title).await?;
            let proposed = publish_shown(state, row, agent, id, None)
                .await
                .unwrap_or_else(|e| format!("Publishing it was refused: {e}"));
            Ok(format!("{answer} {proposed}"))
        }
        (Some(path), None) => shown.show(row, path, title).await,
        (None, Some(_)) if publish => {
            Err("a port can't be published; publish a file you show instead".into())
        }
        (None, Some(port)) => shown.show_port(row.id, port, title).await,
        (Some(_), Some(_)) => {
            Err("give `path` or `port`, not both: show each with its own call".into())
        }
        (None, None) => Err("give the `path` of the file to show, or the `port` you serve".into()),
    }
}

async fn retract_shown(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id = proposal_id(arguments).ok_or("give the shown id, as `show_user` returned it")?;
    let reason = reason(arguments)?;
    crate::shown::Shown::of(state)
        .retract(session, id, reason)
        .await
}

async fn propose_publish(
    state: &AppState,
    row: &db::SessionRow,
    agent: Option<&SpanContext>,
    arguments: &Value,
) -> Result<String, String> {
    let id = arguments["shown"]
        .as_str()
        .and_then(|s| s.trim().parse().ok())
        .ok_or("give the `shown` id, as `show_user` returned it")?;
    let site = match &arguments["site"] {
        Value::Null => None,
        Value::Bool(site) => Some(*site),
        _ => return Err("`site` is true or false".into()),
    };
    publish_shown(state, row, agent, id, site)
        .await
        .map_err(|e| format!("Proposal refused: {e}"))
}

/// Freezes a shown file and proposes publishing it, traced as any other proposal.
async fn publish_shown(
    state: &AppState,
    row: &db::SessionRow,
    agent: Option<&SpanContext>,
    id: Uuid,
    site: Option<bool>,
) -> Result<String, String> {
    let mut span = state.traces.span(
        "sloppod.proposal",
        row.id,
        agent,
        vec![KeyValue::new(
            "sloppod.proposal.tool",
            crate::publications::TOOL,
        )],
    );
    crate::publications::propose(state, row, id, site, span.traceparent())
        .await
        .inspect_err(|e| span.fail(e.clone()))
}

async fn retract_clipboard(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id =
        proposal_id(arguments).ok_or("give the card's id, as `copy_to_clipboard` returned it")?;
    reason(arguments)?;
    // The card is the call in the session's log, and its result there names the id: an id that's nowhere in it isn't
    // one of this session's cards.
    let shown = db::log_mentions(&state.db, session, &format!("(clip {id})"))
        .await
        .map_err(failure_message)?;
    if !shown {
        return Err("no such card of yours".into());
    }
    Ok("Retracted: its card stays in the chat, muted, with your reason, and can't be copied. If it changed, offer the new text.".into())
}

async fn tag_session(
    state: &AppState,
    row: &db::SessionRow,
    agent: Option<&SpanContext>,
    tool: &str,
    arguments: &Value,
) -> Result<String, String> {
    let name = arguments["name"]
        .as_str()
        .filter(|n| !n.trim().is_empty())
        .ok_or("give the tag's `name`")?;
    let tagging = if tool == ADD_TAG {
        crate::tags::agent_add(&state.db, &row.owner, row.id, name).await?
    } else {
        crate::tags::agent_remove(&state.db, &row.owner, row.id, name).await?
    };
    match tagging {
        AgentTagging::Done(message) => {
            state.hub.broadcast_session(row.id).await;
            Ok(message)
        }
        // It changes what the agent is told, so the owner decides (ADR 31).
        AgentTagging::Instructed(_) => propose(state, row.id, agent, tool, arguments.clone()).await,
        // Creating a tag is the owner's to decide (ADR 31): only its name, with the agent's reason.
        AgentTagging::New(name) => {
            let arguments = json!({"name": name, "reason": arguments["reason"]});
            let proposed =
                propose(state, row.id, agent, proposals::NEW_TAG_TOOL, arguments).await?;
            let choices = crate::tags::choices(&state.db, &row.owner).await;
            Ok(format!(
                "The user has no tag called {name}, so this proposes creating it and tagging the session with it. \
                 {proposed} If you meant one of the user's tags, withdraw the proposal and add that one instead; \
                 {choices}."
            ))
        }
    }
}

async fn name_session(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let title = arguments["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("give the session's `title`")?;
    if title.contains('\n') || title.chars().count() > NAME_LIMIT {
        return Err(format!(
            "keep the name to one line under {NAME_LIMIT} characters"
        ));
    }
    if !db::set_agent_title(&state.db, session, title)
        .await
        .map_err(failure_message)?
    {
        return Err("this session's title was chosen for it, so it keeps that one".into());
    }
    state.hub.broadcast_session(session).await;
    Ok(format!("The session is named \"{title}\"."))
}

/// How long a session's status may be, in characters: it's a line on its card (ADR 35).
const STATUS_LIMIT: usize = 140;

fn set_status_tool() -> Value {
    json!({
        "name": SET_STATUS,
        "description": "Say in one line what this session is working on and where that stands, for the user's view of their sessions, e.g. \"Adding the status column; migration done, wiring the API next\" or \"Waiting on review of #702; nothing else to do\". It's shown with how long ago you set it, next to what the runtime sees of the session, and replaces the line you set before. Set it once you know the task, when the work moves to another stage (building, waiting on CI or review, blocked on the user) and before you go quiet, saying what you wait for; call it in the same message as another tool call where you can. `finish_session`'s summary takes its place.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "The status, one line, under 140 characters"},
            },
            "required": ["text"],
        },
    })
}

async fn set_status(state: &AppState, session: Uuid, arguments: &Value) -> Result<String, String> {
    let text = arguments["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("give the status's `text`")?;
    if text.contains('\n') || text.chars().count() > STATUS_LIMIT {
        return Err(format!(
            "keep the status to one line under {STATUS_LIMIT} characters"
        ));
    }
    db::set_status(&state.db, session, Some(text))
        .await
        .map_err(failure_message)?;
    state.hub.broadcast_session(session).await;
    Ok("Status set.".into())
}

async fn ask_user(state: &AppState, session: Uuid, arguments: &Value) -> Result<String, String> {
    let id = state
        .hub
        .ask(session, arguments["questions"].clone())
        .await?;
    Ok(format!(
        "Asked (question {id}). The answer arrives later as a message; carry on with what doesn't depend on it. If it no longer applies, `withdraw_question` takes it back."
    ))
}

/// What the agent may give as the reason for taking something back, in characters.
const REASON_LIMIT: usize = 500;

fn reason(arguments: &Value) -> Result<&str, String> {
    let reason = arguments["reason"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    if reason.is_empty() {
        return Err("give the `reason` it no longer applies; the user sees it".into());
    }
    if reason.chars().count() > REASON_LIMIT {
        return Err(format!("keep the reason under {REASON_LIMIT} characters"));
    }
    Ok(reason)
}

async fn withdraw_question(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id = proposal_id(arguments).ok_or("give the question's id, as `ask_user` returned it")?;
    state
        .hub
        .withdraw_question(session, id, reason(arguments)?)
        .await?;
    Ok("Withdrawn: the question is closed for the user, with your reason.".into())
}

async fn retract_highlight(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id = proposal_id(arguments).ok_or("give the highlight's id, as `highlight` returned it")?;
    let reason = reason(arguments)?;
    match db::retract_highlight(&state.db, session, id, reason)
        .await
        .map_err(failure_message)?
    {
        db::Retraction::Retracted(row) => {
            crate::highlights::trace_closed(state, &row);
            state.hub.broadcast_highlight(&row.to_api());
            Ok("Retracted: it leaves the user's list, and stays in the chat, muted, with your reason. If it changed, highlight the new state.".into())
        }
        db::Retraction::Seen => Err("the user has already seen it, so it can't be taken back; say what changed in a reply, or highlight the new state".into()),
        db::Retraction::AlreadyRetracted => Err("it was retracted already".into()),
        db::Retraction::NotFound => Err("no such highlight of yours".into()),
    }
}

async fn list_grants_text(state: &AppState, session: Uuid) -> Result<String, String> {
    match db::get_session(&state.db, session).await {
        Ok(Some(row)) => {
            let requestable = match row.role() {
                SessionRole::Review => Vec::new(),
                _ => crate::grants::requestable_lines(
                    &state.db,
                    &state.credentials,
                    &sloppod_observe::config::PACKAGE_HOSTS,
                    &state.kube_access,
                    &row.context(),
                )
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(%session, error = %e, "listing what a session can ask for");
                    Vec::new()
                }),
            };
            let owner_hosts: Vec<String> = match db::owner_hosts(&state.db, &row.owner).await {
                Ok(hosts) => hosts.into_iter().map(|h| h.host).collect(),
                Err(e) => {
                    tracing::warn!(%session, error = %e, "listing the owner's hosts");
                    Vec::new()
                }
            };
            let mut grants = grant_lines(&row.to_api().grants);
            for grant in &row.context().grants {
                if grant.capability == sloppod_contracts::capability::KUBE
                    && !state.kube_access.as_approved(&grant.params)
                {
                    grants.push(format!(
                        "- Suspended: the Kubernetes access at level {} gives nothing now, since its level's rules changed \
                         after it was approved. Ask for it again with `request_grant` if it's still needed.",
                        grant.param("level").unwrap_or_default()
                    ));
                }
            }
            if !owner_hosts.is_empty() {
                grants.push(format!(
                    "- The user lets all their sessions reach these hosts directly, as with `host`: {}.",
                    owner_hosts.join(", ")
                ));
            }
            let mut text = grant_list(grants, &requestable, &row.role());
            let grants = row.context().grants;
            match crate::oauth::lapsed_lines(state, &row.owner, &grants).await {
                Ok(lines) => {
                    for line in lines {
                        text.push_str(&format!("\n{line}"));
                    }
                }
                Err(e) => {
                    tracing::warn!(%session, error = %e, "listing a session's lapsed sign-ins")
                }
            }
            for line in sloppod_provisions::limits::refused_accounts(state, &row).await {
                text.push_str(&format!("\n{line}"));
            }
            Ok(text)
        }
        _ => Err("couldn't load the session".into()),
    }
}

fn proposal_id(arguments: &Value) -> Option<Uuid> {
    arguments["id"].as_str().and_then(|s| s.parse().ok())
}

async fn get_proposal(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let proposal = match proposal_id(arguments) {
        Some(id) => db::get_proposal(&state.db, id).await.ok().flatten(),
        None => None,
    };
    match proposal {
        Some(p) if p.session_id == session => Ok(proposal_text(&p.to_api())),
        _ => Err("no such proposal".into()),
    }
}

/// A proposal as `get_proposal` tells it: where it stands and how it went, without the payload the agent wrote itself.
fn proposal_text(p: &sloppod_protocol::api::Proposal) -> String {
    let mut out = format!("Proposal {} ({}): {}", p.id, p.kind, p.status.as_str());
    if let Some(summary) = &p.summary {
        out.push_str(&format!(", {summary}"));
    }
    out.push_str(&format!("\nMade {}", p.created_at));
    if let Some(at) = &p.decided_at {
        out.push_str(&format!(", decided {at}"));
        if let Some(by) = &p.decided_by {
            out.push_str(&format!(" by {by}"));
        }
    }
    out.push('\n');
    if let Some(reason) = &p.reason {
        out.push_str(&format!("Reason: {reason}\n"));
    }
    if let Some(error) = &p.error {
        out.push_str(&format!("Error: {error}\n"));
    }
    if let Some(result) = &p.result {
        out.push_str(&format!("Result: {result}\n"));
    }
    out
}

async fn withdraw_proposal(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id = proposal_id(arguments).ok_or("give the proposal's id")?;
    let reason = arguments["reason"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    match db::withdraw_proposal(&state.db, id, session, reason).await {
        Ok(Some(row)) => {
            proposals::withdrawn(state, &row).await;
            Ok(format!("Proposal {id} is withdrawn."))
        }
        Ok(None) => Err(
            "no undecided proposal of yours with that id; decided ones can't be withdrawn".into(),
        ),
        Err(e) => Err(format!("couldn't withdraw it: {}", failure_message(e))),
    }
}

/// `update_work` `add_item` with `unattended: true`: adds the item and, in the same call, files the plan proposal
/// marking it, which only the owner decides (#542).
async fn add_unattended(
    state: &AppState,
    session: Uuid,
    agent: Option<&SpanContext>,
    row: &db::SessionRow,
    arguments: &Value,
) -> Result<String, String> {
    let added = work::agent::add_unattended(&state.db, &row.context(), arguments).await?;
    let mut span = state.traces.span(
        "sloppod.proposal",
        session,
        agent,
        vec![KeyValue::new(
            "sloppod.proposal.tool",
            work::agent::UPDATE.to_owned(),
        )],
    );
    let filed = proposals::propose_prepared(
        state,
        session,
        work::agent::PLAN_KIND,
        added.mark,
        span.traceparent(),
    )
    .await;
    match filed {
        Ok(proposal) => {
            span.set_attribute(KeyValue::new(
                "sloppod.proposal.id",
                proposal.id.to_string(),
            ));
            Ok(format!(
                "Done: {} (item {}). Proposal {} marks it unattended, with its description as written, once the user \
                 approves it; changing the description before then withdraws it, and you're told.",
                added.line, added.item.id, proposal.id
            ))
        }
        Err(e) => {
            span.fail(e.clone());
            Err(format!(
                "Added: {} (item {}), but proposing to mark it unattended was refused: {e}",
                added.line, added.item.id
            ))
        }
    }
}

async fn propose(
    state: &AppState,
    session: Uuid,
    agent: Option<&SpanContext>,
    tool: &str,
    arguments: Value,
) -> Result<String, String> {
    let mut span = state.traces.span(
        "sloppod.proposal",
        session,
        agent,
        vec![KeyValue::new("sloppod.proposal.tool", tool.to_owned())],
    );
    let proposal = proposals::propose(state, session, tool, arguments, span.traceparent())
        .await
        .map_err(|e| {
            span.fail(e.clone());
            format!("Proposal refused: {e}")
        })?;
    span.set_attribute(KeyValue::new(
        "sloppod.proposal.id",
        proposal.id.to_string(),
    ));
    span.set_attribute(KeyValue::new(
        "sloppod.proposal.kind",
        proposal.kind.clone(),
    ));
    span.set_attribute(KeyValue::new(
        "sloppod.proposal.status",
        proposal.status.to_string(),
    ));
    // A code review asks no human: it ends with its findings, and nothing is carried out.
    if proposal.kind == proposals::CODE_REVIEW {
        return Ok(proposals::code_review_started(&proposal));
    }
    let note = state
        .proposals
        .get(&proposal.kind)
        .and_then(|kind| kind.proposed_note(&proposal.payload))
        .map(|note| format!(" {note}"))
        .unwrap_or_default();
    let reply = match proposal.status {
        ProposalStatus::InReview => format!(
            "Proposal {} created; another model is reviewing it before a human sees it. Its findings, if any, come \
             back to you.",
            proposal.id
        ),
        ProposalStatus::Pending => format!(
            "Proposal {} created and waiting for human review. Nothing has happened yet; once it's approved sloppod \
             carries it out. Check its status with get_proposal.",
            proposal.id
        ),
        _ => format!(
            "Proposal {} was approved by a standing approval and is being carried out; you'll be told how it went. \
             Check its status with get_proposal.",
            proposal.id
        ),
    };
    Ok(format!("{reply}{note}"))
}

/// A line for each of a session's grants, saying what it lets it do.
fn grant_lines(grants: &[sloppod_protocol::api::Grant]) -> Vec<String> {
    grants
        .iter()
        .map(|g| {
            let until = g
                .expires_at
                .as_ref()
                .map(|at| format!(" (until {at})"))
                .unwrap_or_default();
            format!(
                "- {}: {}{until}",
                g.capability,
                g.description.as_deref().unwrap_or_default()
            )
        })
        .collect()
}

fn grant_list(mut lines: Vec<String>, requestable: &[String], role: &SessionRole) -> String {
    if !requestable.is_empty() {
        lines.push("You can ask for these with `request_grant`:".into());
        lines.extend(requestable.iter().cloned());
    }
    let next = role
        .repo_advice()
        .map(|advice| format!("; for another repository, {advice}"))
        .unwrap_or_default();
    lines.push(format!("Anything else is refused{next}."));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;
    use sloppod_base::api_error::ErrorKind;

    /// Reviewers never read histories (#506); a work session always has the tools, for its own.
    #[test]
    fn a_reviewer_has_no_history_tools() {
        let names = |tools: Vec<Value>| {
            tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        for tool in [history::LIST, history::SEARCH, history::READ] {
            assert!(!names(review_tools()).contains(&tool.to_owned()), "{tool}");
            assert!(
                names(history::tools(false, false)).contains(&tool.to_owned()),
                "{tool}"
            );
        }
    }

    #[test]
    fn an_agent_hears_when_its_tools_change_from_what_it_was_given() {
        let streams = ToolStreams::default();
        let session = Uuid::new_v4();
        let before = [json!({"name": "ask_user"})];
        let after = [json!({"name": "ask_user"}), json!({"name": "list_work"})];
        // Not listed yet: it gets the current list when it asks.
        assert!(!streams.changed(session, &after));
        streams.listed(session, &before);
        // No stream open: nobody to tell, and it still has what it was given.
        assert!(!streams.changed(session, &after));
        let mut changed = streams.subscribe(session);
        assert!(!streams.changed(session, &before));
        assert!(streams.changed(session, &after));
        assert!(changed.try_recv().is_ok());
        assert!(!streams.changed(session, &after), "told once");
        assert!(
            streams.changed(session, &before),
            "and again when they change back"
        );
        streams.forget(session);
        assert!(!streams.changed(session, &after));
    }

    #[test]
    fn a_change_missed_while_no_stream_was_open_is_told_when_one_opens() {
        let streams = ToolStreams::default();
        let session = Uuid::new_v4();
        let before = [json!({"name": "ask_user"})];
        let after = [json!({"name": "ask_user"}), json!({"name": "list_work"})];
        streams.listed(session, &before);
        let stream = streams.subscribe(session);
        drop(stream);
        // The grant changes while the stream is closed: nobody hears.
        assert!(!streams.changed(session, &after));
        // Reopened with no further change, it's told of the one it missed, until it lists the tools again.
        let _stream = streams.subscribe(session);
        assert!(streams.stale(session, &after));
        streams.listed(session, &after);
        assert!(!streams.stale(session, &after));
    }

    /// The runtime restarted while the agent ran (a deploy): its client keeps the list it was given before and only
    /// opens its stream again, so the runtime doesn't know what it has. A grant changed after that still reaches it
    /// (#323, when a `work` grant added after a deploy never showed).
    #[test]
    fn an_agent_whose_list_the_runtime_doesnt_know_is_told_of_a_change() {
        let streams = ToolStreams::default();
        let session = Uuid::new_v4();
        let after = [json!({"name": "ask_user"}), json!({"name": "list_work"})];
        // Its stream opens again: it's told at once, since its list may be from before.
        let mut stream = streams.subscribe(session);
        assert!(streams.stale(session, &after));
        // The grant changes before it lists again: it's told on the stream.
        assert!(streams.changed(session, &after));
        assert!(stream.try_recv().is_ok());
        assert!(!streams.stale(session, &after));
        assert!(!streams.changed(session, &after), "told once");
    }

    #[test]
    fn only_a_session_the_user_talks_to_can_highlight() {
        assert!(highlight_offered(&SessionRole::Work));
        assert!(!highlight_offered(&SessionRole::SubSession {
            parent: "p".into()
        }));
        assert!(!highlight_offered(&SessionRole::Review));
        assert!(!highlight_offered(&SessionRole::Utility));
        assert_eq!(highlight_tool()["name"], HIGHLIGHT);
        assert_eq!(retract_highlight_tool()["name"], RETRACT_HIGHLIGHT);
        assert_eq!(copy_to_clipboard_tool()["name"], COPY_TO_CLIPBOARD);
        assert_eq!(retract_clipboard_tool()["name"], RETRACT_CLIPBOARD);
        assert_eq!(withdraw_question_tool()["name"], WITHDRAW_QUESTION);
    }

    /// The tag tools propose for a tag with instructions (ADR 31) through kinds of the same names, which aren't listed
    /// a second time.
    #[tokio::test]
    async fn the_tag_tools_are_listed_once_and_propose_through_their_kinds() {
        let db = sqlx::PgPool::connect_lazy("postgres://unused").unwrap();
        let mut kinds = ProposalKinds::default();
        kinds.register(std::sync::Arc::new(proposals::SessionTag::adding(
            db.clone(),
        )));
        kinds.register(std::sync::Arc::new(proposals::SessionTag::removing(
            db.clone(),
        )));
        kinds.register(std::sync::Arc::new(proposals::NewTag::new(db)));
        let context = SessionContext {
            session_id: Uuid::nil().to_string(),
            owner: "dev".into(),
            grants: Vec::new(),
            role: SessionRole::Work,
        };
        let tools = listed(&kinds, SessionKind::Work, &context, false, &[], false);
        for tool in [ADD_TAG, REMOVE_TAG] {
            assert_eq!(
                tools.iter().filter(|t| t["name"] == tool).count(),
                1,
                "{tool}"
            );
            assert!(kinds.by_tool(tool).is_some(), "{tool}");
        }
        assert!(!tools.iter().any(|t| t["name"] == proposals::NEW_TAG_TOOL));
        assert!(kinds.by_tool(proposals::NEW_TAG_TOOL).is_some());
    }

    #[test]
    fn a_finish_takes_a_summary_within_its_limit() {
        assert_eq!(finish_session_tool()["name"], FINISH_SESSION);
        assert_eq!(
            finish_summary(&json!({"summary": " Answered it "})),
            Ok("Answered it")
        );
        assert!(finish_summary(&json!({"summary": "  "})).is_err());
        assert!(finish_summary(&json!({})).is_err());
        let long = "x".repeat(FINISH_LIMIT + 1);
        assert!(finish_summary(&json!({ "summary": long })).is_err());
    }

    #[test]
    fn copy_to_clipboard_takes_text_within_its_limit() {
        assert!(
            copy_to_clipboard(&json!({"text": "kubectl get pods", "label": "Command"})).is_ok()
        );
        assert!(copy_to_clipboard(&json!({"text": "  "})).is_err());
        assert!(copy_to_clipboard(&json!({})).is_err());
        assert!(copy_to_clipboard(&json!({"text": "x", "label": 3})).is_err());
        let long = "x".repeat(CLIPBOARD_LIMIT + 1);
        assert!(copy_to_clipboard(&json!({ "text": long })).is_err());
    }

    /// `get_proposal` says where a proposal stands as text, without echoing the payload the agent wrote (#552).
    #[test]
    fn a_proposal_is_told_as_text_without_its_payload() {
        let id = Uuid::from_u128(1);
        let proposal = sloppod_protocol::api::Proposal {
            id,
            session_id: Uuid::nil(),
            kind: "github.pr.create".into(),
            status: ProposalStatus::Executed,
            payload: json!({"body": "a long body the agent wrote"}),
            result: Some(json!({"url": "https://github.com/o/r/pull/1"})),
            error: None,
            reason: None,
            created_at: "2026-12-04T20:00:00Z".into(),
            decided_at: Some("2026-12-04T21:00:00Z".into()),
            decided_by: Some("dev".into()),
            review_session_id: None,
            review_skipped: false,
            summary: Some("Open a pull request on o/r".into()),
            version: None,
            progress: None,
            unreviewed: None,
        };
        assert_eq!(
            proposal_text(&proposal),
            format!(
                "Proposal {id} (github.pr.create): executed, Open a pull request on o/r\nMade 2026-12-04T20:00:00Z, \
                 decided 2026-12-04T21:00:00Z by dev\nResult: {{\"url\":\"https://github.com/o/r/pull/1\"}}\n"
            )
        );
    }

    #[test]
    fn the_grant_list_points_to_request_repository_only_where_it_exists() {
        assert!(grant_list(Vec::new(), &[], &SessionRole::Work).contains("request_repository"));
        let sub = grant_list(
            Vec::new(),
            &[],
            &SessionRole::SubSession { parent: "p".into() },
        );
        assert!(!sub.contains("request_repository"), "{sub}");
        assert!(sub.contains("your report"), "{sub}");
        assert_eq!(
            grant_list(Vec::new(), &[], &SessionRole::Review),
            "Anything else is refused."
        );
    }

    #[test]
    fn the_grant_list_says_what_can_be_asked_for_with_request_grant() {
        let list = grant_list(
            Vec::new(),
            &["- packages: crates.io.".into()],
            &SessionRole::Work,
        );
        assert!(
            list.starts_with(
                "You can ask for these with `request_grant`:\n- packages: crates.io.\n"
            ),
            "{list}"
        );
        assert!(!grant_list(Vec::new(), &[], &SessionRole::Work).contains("request_grant"));
    }

    /// A session whose tools a test sets, with the runtime's own change tracking.
    struct Fake {
        id: Uuid,
        streams: ToolStreams,
        tools: StdMutex<Vec<Value>>,
        /// Set, `tools/list` fails with it.
        failing: StdMutex<Option<ErrorKind>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                id: Uuid::new_v4(),
                streams: ToolStreams::default(),
                tools: StdMutex::new(vec![json!({"name": "ask_user"})]),
                failing: StdMutex::default(),
            }
        }

        /// What a grant change does: the session has another tool, and its agent is told.
        fn grant(&self) -> bool {
            let mut tools = self.tools.lock().unwrap();
            tools.push(json!({"name": "list_work"}));
            self.streams.changed(self.id, &tools)
        }
    }

    impl Session for Fake {
        fn version(&self) -> &str {
            "test"
        }

        async fn tools(&self) -> Result<Vec<Value>, ApiError> {
            if let Some(kind) = *self.failing.lock().unwrap() {
                return Err(ApiError::new(kind, "this session no longer exists"));
            }
            Ok(self.tools.lock().unwrap().clone())
        }

        async fn call(&self, params: &Value) -> Value {
            text(
                format!("called {}", params["name"].as_str().unwrap()),
                false,
            )
        }

        fn listed(&self, tools: &[Value]) {
            self.streams.listed(self.id, tools);
        }

        fn subscribe(&self) -> broadcast::Receiver<()> {
            self.streams.subscribe(self.id)
        }

        fn stale(&self, tools: &[Value]) -> bool {
            self.streams.stale(self.id, tools)
        }
    }

    const KEY_INFO: &str = META_SERVER_INFO;

    fn modern_meta(version: &str) -> Value {
        json!({
            META_VERSION: version,
            META_CAPABILITIES: {},
            META_CLIENT_INFO: {"name": "test", "version": "1"},
        })
    }

    fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id.into(), "method": method, "params": params})
    }

    /// Posts as a client does: the stateless era's headers say what the body does, the version being `version` where
    /// it's given.
    async fn post(session: &Fake, message: Value, version: Option<&str>) -> (StatusCode, Value) {
        let text = |v: &Value| v.as_str().map(str::to_owned);
        let meta_version = text(&message["params"]["_meta"][META_VERSION]);
        let (method, name) = (text(&message["method"]), text(&message["params"]["name"]));
        let headers = Headers {
            version: version.or(meta_version.as_deref()),
            method: method.as_deref(),
            name: name.as_deref(),
        };
        match serve(session, message, &headers).await {
            Outcome::Reply(status, body) => (status, body),
            _ => panic!("expected a reply"),
        }
    }

    async fn listening(session: &Fake, message: Value) -> Messages {
        let headers = Headers {
            version: Some(STATELESS),
            method: Some("subscriptions/listen"),
            name: None,
        };
        match serve(session, message, &headers).await {
            Outcome::Listen(messages) => messages,
            _ => panic!("expected a stream"),
        }
    }

    async fn next(messages: &mut Messages) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(1), messages.next())
            .await
            .expect("a message")
            .expect("the stream is open")
    }

    #[tokio::test]
    async fn a_2025_client_initializes_lists_and_calls_and_hears_of_a_change_on_the_get_stream() {
        let session = Fake::new();
        let (status, body) = post(
            &session,
            request(1, "initialize", json!({"protocolVersion": "2025-11-25"})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let result = &body["result"];
        assert_eq!(result["protocolVersion"], "2025-11-25");
        assert_eq!(result["serverInfo"]["name"], "sloppod");
        assert_eq!(result["capabilities"]["tools"]["listChanged"], true);
        assert!(result.get("resultType").is_none(), "{result}");
        // The 2025 client also sends no `_meta` afterwards.
        let (_, body) = post(&session, request(2, "ping", json!({})), Some("2025-11-25")).await;
        assert_eq!(body["result"], json!({}));
        let (_, body) = post(&session, request(3, "tools/list", json!({})), None).await;
        assert_eq!(body["result"], json!({"tools": [{"name": "ask_user"}]}));
        // A session that can't list its tools says why, as its kind.
        *session.failing.lock().unwrap() = Some(ErrorKind::NotFound);
        let (_, body) = post(&session, request(30, "tools/list", json!({})), None).await;
        assert_eq!(body["error"]["code"], -32002, "{body}");
        assert_eq!(body["error"]["data"]["code"], "not_found", "{body}");
        assert_eq!(body["error"]["message"], "this session no longer exists");
        *session.failing.lock().unwrap() = None;
        let (_, body) = post(
            &session,
            request(4, "tools/call", json!({"name": "ask_user"})),
            None,
        )
        .await;
        assert_eq!(body["result"]["content"][0]["text"], "called ask_user");
        assert!(body["result"].get("resultType").is_none(), "{body}");

        let mut stream = tool_notices(&session).await;
        assert!(session.grant());
        assert_eq!(
            next(&mut stream).await,
            json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        );
    }

    #[tokio::test]
    async fn a_2026_client_discovers_lists_and_calls_and_hears_of_a_change_on_subscriptions_listen()
    {
        let session = Fake::new();
        let meta = modern_meta(STATELESS);
        let (status, body) = post(
            &session,
            request(1, "server/discover", json!({"_meta": meta})),
            Some(STATELESS),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let result = &body["result"];
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["supportedVersions"], json!(SUPPORTED));
        assert_eq!(result["capabilities"]["tools"]["listChanged"], true);
        assert_eq!(result["_meta"][KEY_INFO]["name"], "sloppod");
        assert!(result["instructions"].is_string());

        let (_, body) = post(
            &session,
            request(2, "tools/list", json!({"_meta": meta})),
            None,
        )
        .await;
        assert_eq!(body["result"]["resultType"], "complete");
        assert_eq!(body["result"]["tools"], json!([{"name": "ask_user"}]));
        assert_eq!(body["result"]["_meta"][KEY_INFO]["version"], "test");
        let (_, body) = post(
            &session,
            request(3, "tools/call", json!({"_meta": meta, "name": "ask_user"})),
            None,
        )
        .await;
        assert_eq!(body["result"]["resultType"], "complete");
        assert_eq!(body["result"]["content"][0]["text"], "called ask_user");

        let mut stream = listening(
            &session,
            request(
                7,
                "subscriptions/listen",
                json!({"_meta": meta, "notifications": {"toolsListChanged": true}}),
            ),
        )
        .await;
        let acknowledged = next(&mut stream).await;
        assert_eq!(
            acknowledged["method"],
            "notifications/subscriptions/acknowledged"
        );
        assert_eq!(
            acknowledged["params"]["notifications"],
            json!({"toolsListChanged": true})
        );
        assert_eq!(acknowledged["params"]["_meta"][META_SUBSCRIPTION], 7);
        assert!(session.grant());
        let notice = next(&mut stream).await;
        assert_eq!(notice["method"], "notifications/tools/list_changed");
        assert_eq!(notice["params"]["_meta"][META_SUBSCRIPTION], 7);
    }

    #[tokio::test]
    async fn a_listener_is_told_of_a_change_it_missed_after_the_acknowledgment() {
        let session = Fake::new();
        let meta = modern_meta(STATELESS);
        post(
            &session,
            request(1, "tools/list", json!({"_meta": meta})),
            None,
        )
        .await;
        // No stream is open, so nobody hears of it.
        assert!(!session.grant());
        let listen = request(
            "l",
            "subscriptions/listen",
            json!({"_meta": meta, "notifications": {"toolsListChanged": true}}),
        );
        let mut stream = listening(&session, listen).await;
        let acknowledged = next(&mut stream).await;
        assert_eq!(
            acknowledged["method"],
            "notifications/subscriptions/acknowledged"
        );
        assert_eq!(acknowledged["params"]["_meta"][META_SUBSCRIPTION], "l");
        let notice = next(&mut stream).await;
        assert_eq!(notice["method"], "notifications/tools/list_changed");
        assert_eq!(notice["params"]["_meta"][META_SUBSCRIPTION], "l");
    }

    #[tokio::test]
    async fn a_listener_that_asked_for_no_notifications_is_acknowledged_and_told_nothing() {
        let session = Fake::new();
        let listen = request(
            1,
            "subscriptions/listen",
            json!({"_meta": modern_meta(STATELESS)}),
        );
        let mut stream = listening(&session, listen).await;
        assert_eq!(
            next(&mut stream).await["params"]["notifications"],
            json!({})
        );
        session.streams.listed(session.id, &[]);
        session.grant();
        let more = tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await;
        assert!(more.is_err(), "{more:?}");
    }

    #[tokio::test]
    async fn an_unsupported_protocol_version_is_refused_in_the_stateless_era_and_negotiated_in_the_other()
     {
        let session = Fake::new();
        let expected = json!({
            "message": "Unsupported protocol version",
            "data": {"supported": SUPPORTED, "requested": "1900-01-01"},
        });
        let (status, body) = post(
            &session,
            request(1, "tools/list", json!({"_meta": modern_meta("1900-01-01")})),
            Some("1900-01-01"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], -32022);
        assert_eq!(body["error"]["message"], expected["message"]);
        assert_eq!(body["error"]["data"], expected["data"]);
        assert_eq!(body["id"], 1);

        // A handshake client asking for a version it doesn't serve is told the newest the era has, and decides itself.
        for requested in ["1900-01-01", STATELESS] {
            let (status, body) = post(
                &session,
                request(2, "initialize", json!({"protocolVersion": requested})),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["result"]["protocolVersion"], "2025-11-25");
        }
        // The oldest a client still offers is served as itself, not negotiated away from it.
        for asked in ["2025-03-26", "2024-11-05"] {
            let (_, body) = post(
                &session,
                request(3, "initialize", json!({"protocolVersion": asked})),
                None,
            )
            .await;
            assert_eq!(body["result"]["protocolVersion"], asked);
        }
        // A 2025 client's version isn't a version of the stateless era either.
        let (status, body) = post(
            &session,
            request(4, "tools/list", json!({"_meta": modern_meta("2025-11-25")})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], -32022);
    }

    #[tokio::test]
    async fn a_2026_request_missing_its_meta_is_invalid_and_a_2026_ping_is_unknown() {
        let session = Fake::new();
        let (status, body) = post(
            &session,
            request(1, "tools/list", json!({})),
            Some(STATELESS),
        )
        .await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (StatusCode::BAD_REQUEST, &json!(-32602))
        );
        let (status, body) = post(
            &session,
            request(
                2,
                "tools/list",
                json!({"_meta": {META_CLIENT_INFO: {"name": "x", "version": "1"}}}),
            ),
            None,
        )
        .await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (StatusCode::BAD_REQUEST, &json!(-32602))
        );
        let (status, body) = post(
            &session,
            request(3, "tools/list", json!({"_meta": {META_VERSION: STATELESS}})),
            None,
        )
        .await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (StatusCode::BAD_REQUEST, &json!(-32602))
        );

        let (status, body) = post(
            &session,
            request(4, "ping", json!({"_meta": modern_meta(STATELESS)})),
            None,
        )
        .await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (StatusCode::NOT_FOUND, &json!(-32601))
        );
    }

    #[tokio::test]
    async fn a_2026_request_whose_headers_dont_match_its_body_is_refused_before_it_runs() {
        let session = Fake::new();
        let call = || {
            request(
                1,
                "tools/call",
                json!({"_meta": modern_meta(STATELESS), "name": "ask_user"}),
            )
        };
        let good = Headers {
            version: Some(STATELESS),
            method: Some("tools/call"),
            name: Some("ask_user"),
        };
        let Outcome::Reply(status, body) = serve(&session, call(), &good).await else {
            panic!("expected a reply");
        };
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["content"][0]["text"], "called ask_user");
        // The name may come Base64-encoded.
        let encoded = Headers {
            name: Some("=?base64?YXNrX3VzZXI=?="),
            ..good
        };
        assert!(matches!(
            serve(&session, call(), &encoded).await,
            Outcome::Reply(StatusCode::OK, _)
        ));

        let cases = [
            (
                Headers {
                    version: None,
                    ..good
                },
                "MCP-Protocol-Version header is missing",
            ),
            (
                Headers {
                    version: Some("2025-11-25"),
                    ..good
                },
                "MCP-Protocol-Version header value '2025-11-25'",
            ),
            (
                Headers {
                    method: None,
                    ..good
                },
                "Mcp-Method header is missing",
            ),
            (
                Headers {
                    method: Some("tools/list"),
                    ..good
                },
                "Mcp-Method header value 'tools/list'",
            ),
            (Headers { name: None, ..good }, "Mcp-Name header is missing"),
            (
                Headers {
                    name: Some("list_work"),
                    ..good
                },
                "Mcp-Name header value 'list_work'",
            ),
            (
                Headers {
                    name: Some("=?base64?bGlzdF93b3Jr?="),
                    ..good
                },
                "Mcp-Name header value 'list_work'",
            ),
            (
                Headers {
                    name: Some("=?base64?!!?="),
                    ..good
                },
                "not valid Base64",
            ),
        ];
        for (headers, why) in cases {
            let Outcome::Reply(status, body) = serve(&session, call(), &headers).await else {
                panic!("expected a reply");
            };
            assert_eq!(status, StatusCode::BAD_REQUEST, "{why}");
            assert_eq!(body["error"]["code"], -32020, "{why}");
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains(why), "{message} should say {why}");
        }
    }

    #[tokio::test]
    async fn a_notification_gets_no_reply() {
        let session = Fake::new();
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(matches!(
            serve(&session, notification, &Headers::default()).await,
            Outcome::Accepted
        ));
    }
}
