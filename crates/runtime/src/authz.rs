//! The per-request authorizer: Envoy's `ext_authz` gRPC API (ADR 11), and the listeners' access log, which says what
//! each request cost in time and bytes.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

use opentelemetry_sdk::metrics::SdkMeterProvider;
use sloppod_contracts::{Decision, HttpRequest, capability, header_ops};
use tonic::{Request, Response, Status, Streaming};

use crate::capabilities::{self, Part};
use crate::{AppState, db, events, sent_links};

mod access_log;
mod ext_authz;
mod kube;
pub mod telemetry;

use access_log::{
    AccessLogService, AccessLogServiceServer, LogEntries, StreamAccessLogsMessage,
    StreamAccessLogsResponse,
};
use ext_authz::{
    APPEND_IF_EXISTS_OR_ADD, Authorization, AuthorizationServer, CheckRequest, CheckResponse,
    DeniedHttpResponse, HeaderValueOption, HttpResponse, HttpStatus, OVERWRITE_IF_EXISTS_OR_ADD,
    OkHttpResponse,
};
use telemetry::{Decided, Of, Telemetry, Verdict};

pub struct Authorizer {
    state: AppState,
    telemetry: Telemetry,
}

/// Serves the authorizer and the access-log service on `addr`, recording their metrics on `meters`.
pub async fn serve(
    addr: SocketAddr,
    state: AppState,
    meters: Option<SdkMeterProvider>,
    closed: crate::closing::Closed,
) -> anyhow::Result<()> {
    let telemetry = Telemetry::new(meters.as_ref(), state.replica);
    tonic::transport::Server::builder()
        .add_service(AuthorizationServer::new(Authorizer {
            state,
            telemetry: telemetry.clone(),
        }))
        .add_service(AccessLogServiceServer::new(AccessLogs { telemetry }))
        // Envoy's connections get a GOAWAY, and the checks in flight on them are answered.
        .serve_with_shutdown(addr, closed.wait())
        .await?;
    Ok(())
}

fn allow(set_headers: Vec<(String, String)>, remove_headers: Vec<String>) -> CheckResponse {
    CheckResponse {
        status: Some(Status::ok("allowed").into()),
        http_response: Some(HttpResponse::Ok(OkHttpResponse {
            headers: set_headers
                .into_iter()
                .map(|(name, value)| {
                    HeaderValueOption::new(name, value, OVERWRITE_IF_EXISTS_OR_ADD)
                })
                .collect(),
            headers_to_remove: remove_headers,
            response_headers_to_add: vec![answered("allow")],
        })),
        dynamic_metadata: None,
    }
}

/// The header every answer of the authorizer's carries back to the client, allowed or refused, which Envoy's own
/// refusals lack: a client, the Helm test above all, can tell that the authorizer answered.
pub const ANSWERED: &str = "x-sloppod-authz";

/// What the egress canary gets for every request.
const CANARY_REFUSAL: &str =
    "sloppod: the egress canary; the authorizer answered, and nothing goes out for it.\n";

fn answered(verdict: &str) -> HeaderValueOption {
    HeaderValueOption::new(ANSWERED, verdict, OVERWRITE_IF_EXISTS_OR_ADD)
}

fn deny(message: &str) -> CheckResponse {
    deny_with(403, message, None)
}

fn deny_with(status: u16, message: &str, content_type: Option<&str>) -> CheckResponse {
    let code = match status {
        200 | 401 | 404 | 429 | 503 => status,
        _ => 403,
    };
    CheckResponse {
        status: Some(Status::permission_denied(message.trim()).into()),
        http_response: Some(HttpResponse::Denied(DeniedHttpResponse {
            status: Some(HttpStatus { code: code.into() }),
            headers: vec![
                HeaderValueOption::new(
                    "content-type",
                    content_type.unwrap_or("text/plain; charset=utf-8"),
                    APPEND_IF_EXISTS_OR_ADD,
                ),
                answered("deny"),
            ],
            body: message.into(),
        })),
        dynamic_metadata: None,
    }
}

/// A check's answer, with what decided it and for which session, for its telemetry.
struct Checked {
    response: CheckResponse,
    decided: Decided,
    session: Option<uuid::Uuid>,
    of: Option<Of>,
    host: String,
}

impl Authorizer {
    /// Decides `check`, timing it: the time goes to `sloppod.authz.duration`, the decision onto the request as
    /// dynamic metadata for the access log, and a span under the session's running turn for a refusal or a slow
    /// check.
    async fn decide(&self, check: CheckRequest) -> CheckResponse {
        let started = chrono::Utc::now();
        let clock = Instant::now();
        let Checked {
            mut response,
            decided,
            session,
            of,
            host,
        } = self.checked(check).await;
        let took = clock.elapsed();
        self.telemetry.checked(&decided, of.as_ref(), took);
        if let Some(session) = session
            && telemetry::spanned(&decided, took)
        {
            telemetry::span(&self.state.traces, session, &decided, &host, started, took);
        }
        response.dynamic_metadata = Some(telemetry::metadata(&decided, of.as_ref()));
        response
    }

    async fn checked(&self, check: CheckRequest) -> Checked {
        // Which session's listener the request came through, stamped by the listener itself (#196); Cilium chooses
        // the listener from the session's own policy, so the pod can't name another.
        if let Some(checked) = canary(&check) {
            return checked;
        }
        let session_id = named_session(&check).and_then(|s| s.parse::<uuid::Uuid>().ok());
        let refused = |response, verdict, host: &str| Checked {
            response,
            decided: Decided::new(verdict, "session"),
            session: session_id,
            of: None,
            host: host.to_owned(),
        };
        let Some(http) = check
            .attributes
            .as_ref()
            .and_then(|a| a.request.as_ref())
            .and_then(|r| r.http.as_ref())
        else {
            return refused(deny("sloppod: not an HTTP request.\n"), Verdict::Deny, "");
        };
        let host = http
            .host
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(session_id) = session_id else {
            tracing::warn!(%host, "request through a listener that names no session");
            return refused(
                deny("sloppod: request through a listener that names no session.\n"),
                Verdict::Deny,
                &host,
            );
        };
        let session = match db::get_session(&self.state.db, session_id).await {
            Ok(Some(session)) => match session.not_acting() {
                None => session,
                Some(why) => {
                    tracing::warn!(session = %session_id, %host, why, "request from a session that can't act");
                    let refused = refused(
                        deny(&format!(
                            "sloppod: this session is {why}, so nothing goes out in its name.\n"
                        )),
                        Verdict::Deny,
                        &host,
                    );
                    // Its agent may retry until its turn ends, e.g. a reviewer's once the review is in: no span each.
                    return Checked {
                        of: Some(of(&session)),
                        decided: refused.decided.clone().expected(),
                        ..refused
                    };
                }
            },
            Ok(None) => {
                return refused(deny("sloppod: unknown session.\n"), Verdict::Deny, &host);
            }
            // Ours, not the request's: say so, so the agent tries again rather than giving up.
            Err(e) => {
                tracing::error!(session = %session_id, %host, error = %e, "loading the session to authorize a request");
                return refused(
                    deny_with(
                        503,
                        "sloppod: couldn't load the session; try again.\n",
                        None,
                    ),
                    Verdict::Error,
                    &host,
                );
            }
        };
        let headers: BTreeMap<String, String> = http
            .headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        // The session's kube listener, which names itself so: the API server, with the session's own token.
        if kube_listener(&check) {
            let (decision, verdict) =
                kube::decide(&self.state, &session, &http.method, &http.path, &headers).await;
            return Checked {
                response: respond(decision),
                decided: Decided::new(verdict, "kube"),
                session: Some(session_id),
                of: Some(of(&session)),
                host,
            };
        }
        let body_truncated = headers
            .get("x-envoy-auth-partial-body")
            .is_some_and(|v| v == "true");
        let body = if http.raw_body.is_empty() {
            http.body.clone().into_bytes()
        } else {
            http.raw_body.clone()
        };
        let request = HttpRequest {
            method: http.method.clone(),
            host: host.clone(),
            path: http.path.clone(),
            headers,
            body,
            body_truncated,
        };
        let (decision, decided) = decide_by(
            &self.state,
            &session,
            &request,
            destination(&check),
            plain(&check),
        )
        .await;
        agent_seen(&self.state.traces, session_id, &decided, &request);
        let response = respond(decision);
        Checked {
            response,
            decided,
            session: Some(session_id),
            of: Some(of(&session)),
            host,
        }
    }
}

/// Links the session's running turn to the agent's trace its model request carries: Claude Code sends its context on
/// each (`CLAUDE_CODE_PROPAGATE_TRACEPARENT`), which most turns make, where few call sloppod's MCP. Only model
/// requests count, as the agent's own; and only the replica the turn runs on knows it.
fn agent_seen(
    traces: &sloppod_observe::traces::Traces,
    session: uuid::Uuid,
    decided: &Decided,
    request: &HttpRequest,
) {
    if decided.by.starts_with("model-")
        && let Some(agent) = request
            .headers
            .get("traceparent")
            .and_then(|value| sloppod_observe::traces::remote(value))
    {
        traces.agent_seen(session, &agent);
    }
}

/// The answer Envoy gets for a decision.
fn respond(decision: Decision) -> CheckResponse {
    match decision {
        Decision::Allow {
            set_headers,
            remove_headers,
        } => {
            let (set_headers, remove_headers) = header_ops(set_headers, remove_headers);
            allow(set_headers, remove_headers)
        }
        Decision::Deny {
            status,
            message,
            content_type,
            ..
        } => deny_with(status, &message, content_type.as_deref()),
    }
}

/// Whether `check` came through a session's kube listener, which says so itself (Cilium picks it from the session's
/// own policy, so the pod can't).
fn kube_listener(check: &CheckRequest) -> bool {
    check
        .attributes
        .as_ref()
        .and_then(|a| a.context_extensions.get("kube"))
        .is_some_and(|kube| kube == "true")
}

/// Whether `check` came through its listener's chain for plain HTTP on port 80, where nothing ties the request's
/// `Host` to where it goes (ADR 11, 2026-12-05).
fn plain(check: &CheckRequest) -> bool {
    check
        .attributes
        .as_ref()
        .and_then(|a| a.context_extensions.get("plain"))
        .is_some_and(|v| v == "true")
}

/// The session `check`'s listener names.
fn named_session(check: &CheckRequest) -> Option<&str> {
    check
        .attributes
        .as_ref()?
        .context_extensions
        .get("session")
        .map(String::as_str)
}

/// The answer to the Helm test's request through the egress canary's listener: refused whatever it asks, so nothing
/// goes out for it, and with no session to look up, so it needs nothing but the authorizer itself.
fn canary(check: &CheckRequest) -> Option<Checked> {
    (named_session(check)? == sloppod_enforcer::CANARY).then(|| {
        let mut response = deny(CANARY_REFUSAL);
        // Its own value, which the test requires: a listener that named no session would get a refusal too.
        if let Some(HttpResponse::Denied(denied)) = &mut response.http_response {
            denied.headers.retain(|option| {
                option
                    .header
                    .as_ref()
                    .is_none_or(|header| header.key != ANSWERED)
            });
            denied.headers.push(answered(sloppod_enforcer::CANARY));
        }
        Checked {
            response,
            decided: Decided::new(Verdict::Deny, "canary"),
            session: None,
            of: None,
            host: String::new(),
        }
    })
}

/// The few-valued attributes of `session`, which its checks are labelled by.
fn of(session: &db::SessionRow) -> Of {
    Of {
        owner: session.owner.clone(),
        kind: sloppod_observe::telemetry::session_kind(session),
    }
}

/// What a session's request to `request.host` gets, wherever it comes from: its pod's egress, or one of its waits'
/// checks (#72), which go out through the same decision so they reach what the pod could, with the same credentials.
/// `destination` is the address the request is on its way to. A host the session reaches neither through a policy
/// behind one of its grants nor as a link the user sent it is refused; its pod's egress doesn't send it here, but
/// this doesn't rely on that.
pub async fn decide(
    state: &AppState,
    session: &db::SessionRow,
    request: &HttpRequest,
    destination: Option<IpAddr>,
) -> Decision {
    decide_by(state, session, request, destination, false)
        .await
        .0
}

/// [`decide`], with what decided it. A `plain` request (plain HTTP on port 80) gets only `web:read`'s rule, whatever
/// its `Host` names: nothing ties that to where it goes.
async fn decide_by(
    state: &AppState,
    session: &db::SessionRow,
    request: &HttpRequest,
    destination: Option<IpAddr>,
    plain: bool,
) -> (Decision, Decided) {
    let host = &request.host;
    let context = session.context();
    let web_read = capabilities::holds(&context, &Part::Web);
    let (decision, by) = if plain {
        if web_read {
            (read_only(request, destination), WEB_READ.to_owned())
        } else {
            (
                Decision::deny(format!(
                    "sloppod: plain HTTP to {host} goes out only with web:read; use https://, or ask for \
                     web:read with request_grant.\n"
                )),
                "plain".to_owned(),
            )
        }
    } else {
        match decide_tls(state, session, &context, request, destination, web_read).await {
            Ok(decided) => decided,
            Err(failed) => return failed,
        }
    };
    if by == WEB_READ && matches!(decision, Decision::Allow { .. }) {
        used(state, session.id);
    }
    let verdict = match &decision {
        Decision::Allow { .. } => {
            tracing::info!(session = %session.id, method = %request.method, %host, path = %request.path_only(), "allow");
            Verdict::Allow
        }
        Decision::Deny {
            status,
            message,
            expected: true,
            ..
        } => {
            tracing::debug!(session = %session.id, method = %request.method, %host, path = %request.path_only(), status, %message, "deny (expected)");
            return (decision, Decided::new(Verdict::Deny, by).expected());
        }
        Decision::Deny {
            status, message, ..
        } => {
            tracing::info!(session = %session.id, method = %request.method, %host, path = %request.path_only(), status, "deny");
            state.events.emit(
                session.id,
                events::egress_denied(host, &request.method, request.path_only(), *status, message),
            );
            Verdict::Deny
        }
    };
    (decision, Decided::new(verdict, by))
}

/// A refusal that's ours, not the request's: the agent should try again rather than give up.
fn unavailable(message: impl Into<String>) -> Decision {
    Decision::Deny {
        status: 503,
        message: message.into(),
        content_type: None,
        expected: false,
    }
}

/// Whether `host` is one the session reaches directly: any method, with no credential and the agent's own headers.
async fn reaches_directly(
    state: &AppState,
    session: &db::SessionRow,
    context: &sloppod_contracts::SessionContext,
    host: &str,
) -> Result<bool, (Decision, Decided)> {
    match crate::lifecycle::direct_hosts(state, context).await {
        Ok(direct) => Ok(direct
            .iter()
            .any(|pattern| sent_links::host_matches(pattern, host))),
        Err(e) => {
            tracing::error!(session = %session.id, %host, error = %e, "reading the session's direct hosts");
            Err((
                unavailable("sloppod: couldn't read the session's hosts; try again.\n"),
                Decided::new(Verdict::Error, "direct"),
            ))
        }
    }
}

/// What decides a request over TLS, where the upstream's handshake ties its `Host` to where it goes: a direct host,
/// a link the user sent, the policy behind a grant the session holds (a host its own grants name included, which is
/// never a direct one, ADR 40), then `web:read`'s rule. `Err` is our own
/// failure, already decided.
async fn decide_tls(
    state: &AppState,
    session: &db::SessionRow,
    context: &sloppod_contracts::SessionContext,
    request: &HttpRequest,
    destination: Option<IpAddr>,
    web_read: bool,
) -> Result<(Decision, String), (Decision, Decided)> {
    let host = &request.host;
    let deciding = state.policies.deciding(context, host);
    // A host the session reaches directly comes first: a link the user sent to it would take the agent's own headers.
    if deciding.is_none() && reaches_directly(state, session, context, host).await? {
        return Ok((Decision::allow(), "direct".to_owned()));
    }
    // A link the user sent is fetched as sent (#507), unless the session reaches its host through a policy anyway.
    let held = deciding.filter(|(_, held)| *held);
    let links = if held.is_some() {
        Ok(Vec::new())
    } else {
        db::live_links(&state.db, session.id, host).await
    };
    let links = match links {
        Ok(targets) => targets
            .into_iter()
            .map(|target| sent_links::Link {
                host: host.clone(),
                target,
            })
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::error!(session = %session.id, %host, error = %e, "loading the links the user sent");
            return Err((
                unavailable("sloppod: couldn't load the session's links; try again.\n"),
                Decided::new(Verdict::Error, "link"),
            ));
        }
    };
    if let Some(decision) = sent_links::decide(&links, request, destination) {
        return Ok((decision, "link".to_owned()));
    }
    if let Some((policy, _)) = held {
        let name = policy.manifest().name;
        return match policy.decide(context, request).await {
            Ok(decision) => Ok((decision, name)),
            Err(e) => {
                tracing::error!(session = %session.id, %host, error = %e, "request policy failed");
                Err((
                    unavailable(format!("sloppod: the {host} policy failed: {e}\n")),
                    Decided::new(Verdict::Error, name),
                ))
            }
        };
    }
    if deciding.is_none() && web_read {
        return Ok((read_only(request, destination), WEB_READ.to_owned()));
    }
    Ok(if !links.is_empty() {
        (sent_links::refusal(request), "link".to_owned())
    } else if deciding.is_some() {
        (
            Decision::deny(format!(
                "sloppod: this session holds no grant that reaches {host}.\n"
            )),
            "no_grant".to_owned(),
        )
    } else {
        (
            Decision::deny(format!(
                "sloppod: this session holds no grant that reaches {host}; web:read would let it read it \
                 (request_grant).\n"
            )),
            "no_policy".to_owned(),
        )
    })
}

/// What decided a request by `web:read`'s rule, for its telemetry.
const WEB_READ: &str = "web_read";

/// `web:read`'s rule (ADR 11): a `GET` or `HEAD` with no body and no upgrade, to a public address, sent with the
/// agent's own headers and no credential of sloppod's.
fn read_only(request: &HttpRequest, destination: Option<IpAddr>) -> Decision {
    let host = &request.host;
    let method = request.method.as_str();
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    let has_body = !request.body.is_empty()
        || request.body_truncated
        || header("content-length").is_some_and(|length| length.trim() != "0")
        || header("transfer-encoding").is_some();
    if !matches!(method, "GET" | "HEAD") || has_body {
        return Decision::deny(format!(
            "sloppod: web:read is read only: only GET and HEAD without a body go out to {host}, not this {method}.\n"
        ));
    }
    if header("upgrade").is_some() {
        return Decision::deny(format!(
            "sloppod: web:read doesn't upgrade connections ({host}).\n"
        ));
    }
    match destination {
        Some(address) if crate::fetch::is_public(address) => Decision::allow(),
        Some(address) => Decision::deny(format!(
            "sloppod: {host} is at {address}, which isn't a public address; web:read reaches public addresses only.\n"
        )),
        None => Decision::deny(format!(
            "sloppod: couldn't tell where the request to {host} was going, so it wasn't sent.\n"
        )),
    }
}

/// How often a request under `web:read` moves its expiry on (ADR 11): its grant runs out a while after it was last
/// used, not every request writes that.
const USED_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

/// Notes that a session used `web:read`, moving its grant's expiry on, at most every [`USED_EVERY`] per replica.
fn used(state: &AppState, session: uuid::Uuid) {
    static LAST: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, Instant>>,
    > = std::sync::LazyLock::new(Default::default);
    let now = Instant::now();
    {
        let mut last = LAST.lock().expect("web:read's last uses");
        if last
            .get(&session)
            .is_some_and(|at| now.duration_since(*at) < USED_EVERY)
        {
            return;
        }
        last.retain(|_, at| now.duration_since(*at) < USED_EVERY);
        last.insert(session, now);
    }
    let db = state.db.clone();
    tokio::spawn(async move {
        if let Err(e) = db::slide_grants(&db, session, capability::WEB_READ).await {
            tracing::warn!(%session, error = %e, "moving web:read's expiry on");
            // Free for the next request to try again, unless another has taken it since.
            let mut last = LAST.lock().expect("web:read's last uses");
            if last.get(&session) == Some(&now) {
                last.remove(&session);
            }
        }
    });
}

#[tonic::async_trait]
impl Authorization for Authorizer {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        let check = request.into_inner();
        // The Helm test's request isn't a session's, so it doesn't count as sessions' egress reaching the authorizer.
        let session = named_session(&check) != Some(sloppod_enforcer::CANARY);
        let response = self.decide(check).await;
        if session {
            crate::metrics::decided(matches!(response.http_response, Some(HttpResponse::Ok(_))));
        }
        Ok(Response::new(response))
    }
}

/// The listeners' access log: each entry's times and sizes go to the egress metrics.
pub struct AccessLogs {
    telemetry: Telemetry,
}

#[tonic::async_trait]
impl AccessLogService for AccessLogs {
    async fn stream_access_logs(
        &self,
        request: Request<Streaming<StreamAccessLogsMessage>>,
    ) -> Result<Response<StreamAccessLogsResponse>, Status> {
        let mut stream = request.into_inner();
        let mut connections = telemetry::Connections::default();
        let mut entries = 0usize;
        loop {
            match stream.message().await {
                Ok(Some(message)) => {
                    let Some(LogEntries::HttpLogs(logs)) = message.log_entries else {
                        continue;
                    };
                    if entries == 0 {
                        tracing::info!("a listener access-log stream opened");
                    }
                    entries += logs.log_entry.len();
                    for entry in &logs.log_entry {
                        let samples = telemetry::samples(entry, &mut connections);
                        if tracing::enabled!(tracing::Level::DEBUG)
                            && let Some(entry) = telemetry::describe(&samples)
                        {
                            tracing::debug!(%entry, "an egress request");
                        }
                        self.telemetry.logged(&samples);
                    }
                }
                Ok(None) => {
                    tracing::info!(entries, "a listener access-log stream ended");
                    return Ok(Response::new(StreamAccessLogsResponse {}));
                }
                Err(e) => {
                    tracing::warn!(error = %e, entries, "reading the listeners' access log");
                    return Err(e);
                }
            }
        }
    }
}

/// The address the request was on its way to, as the listener saw the connection: the session's original
/// destination, which Cilium redirected to the listener.
fn destination(check: &CheckRequest) -> Option<IpAddr> {
    check
        .attributes
        .as_ref()?
        .destination
        .as_ref()?
        .address
        .as_ref()?
        .socket_address
        .as_ref()?
        .address
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn unhex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    // The bytes below were encoded by envoy-types 0.7.7 (Envoy's own messages, every field set), so these tests hold
    // the hand-declared subset to the wire format.

    #[test]
    fn reads_a_check_request() {
        let check = CheckRequest::decode(&unhex(concat!(
            "0ada010a1c0a140a12120831302e302e302e3518a01f2a01723001120173220170121a0a180a16120c3134302e38322e3131322e",
            "3318bb032a01723001226d126b0a036964311204504f53541a200a0c436f6e74656e742d5479706512106170706c69636174696f",
            "6e2f6a736f6e220c2f7265706f732f783f793d312a126170692e6769746875622e636f6d3a3434333205687474707348075208",
            "485454502f312e3162077b2261223a317d522f0a0773657373696f6e122430313935643361302d303030302d373030302d38",
            "3030302d303030303030303030303030",
        ))[..])
        .unwrap();
        let attributes = check.attributes.as_ref().unwrap();
        assert_eq!(
            attributes.context_extensions["session"],
            "0195d3a0-0000-7000-8000-000000000000"
        );
        let http = attributes.request.as_ref().unwrap().http.as_ref().unwrap();
        assert_eq!(http.method, "POST");
        assert_eq!(http.host, "api.github.com:443");
        assert_eq!(http.path, "/repos/x?y=1");
        assert_eq!(http.headers["Content-Type"], "application/json");
        assert_eq!(http.body, "");
        assert_eq!(http.raw_body, b"{\"a\":1}");
        assert_eq!(destination(&check), Some("140.82.112.3".parse().unwrap()));
    }

    #[test]
    fn no_refusal_uses_the_status_of_an_authorizer_that_cant_be_asked() {
        // The listener rewrites that status, as Envoy's own, to say the authorizer is down.
        let code = |status| deny_with(status, "no", None).http_response;
        let Some(HttpResponse::Denied(denied)) = code(sloppod_enforcer::AUTHZ_UNAVAILABLE) else {
            panic!("not a denial");
        };
        assert_eq!(denied.status.unwrap().code, 403);
    }

    // The answered header's bytes were written by hand from `external_auth.proto` (`OkHttpResponse`'s
    // `response_headers_to_add` is field 6), on top of the bytes from envoy-types.

    #[test]
    fn writes_a_denial() {
        assert_eq!(
            hex(&deny_with(429, "sloppod: no.\n", None).encode_to_vec()),
            concat!(
                "0a100807120c736c6f70706f643a206e6f2e125e0a0308ad03122b0a290a0c636f6e74656e742d747970651219746578742f",
                "706c61696e3b20636861727365743d7574662d38121b0a170a0f782d736c6f70706f642d617574687a120464656e79180",
                "21a0d736c6f70706f643a206e6f2e0a",
            )
        );
    }

    #[test]
    fn writes_an_allowance() {
        assert_eq!(
            hex(&allow(
                vec![("authorization".into(), "Bearer t".into())],
                vec!["authorization".into()]
            )
            .encode_to_vec()),
            concat!(
                "0a091207616c6c6f7765641a4c121d0a190a0d617574686f72697a6174696f6e1208426561726572207418022a0d617574686f",
                "72697a6174696f6e321c0a180a0f782d736c6f70706f642d617574687a1205616c6c6f771802",
            )
        );
    }

    fn check_through(session: &str) -> CheckRequest {
        CheckRequest {
            attributes: Some(ext_authz::AttributeContext {
                destination: None,
                request: Some(ext_authz::AttributeRequest {
                    http: Some(ext_authz::HttpRequest {
                        method: "GET".into(),
                        host: "192.0.2.1".into(),
                        path: "/".into(),
                        ..Default::default()
                    }),
                }),
                context_extensions: [("session".to_owned(), session.to_owned())].into(),
            }),
        }
    }

    fn answer_of(response: &CheckResponse) -> Option<&str> {
        let headers = match response.http_response.as_ref()? {
            HttpResponse::Denied(denied) => &denied.headers,
            HttpResponse::Ok(ok) => &ok.response_headers_to_add,
        };
        headers
            .iter()
            .filter_map(|option| option.header.as_ref())
            .find(|header| header.key == ANSWERED)
            .map(|header| header.value.as_str())
    }

    #[test]
    fn every_answer_says_it_is_the_authorizer_s() {
        assert_eq!(answer_of(&allow(vec![], vec![])), Some("allow"));
        for status in [403, 404, 429, 503] {
            assert_eq!(answer_of(&deny_with(status, "no", None)), Some("deny"));
        }
    }

    /// The canary is refused without a session to look up, so its answer needs nothing but the authorizer itself.
    #[test]
    fn the_canary_is_always_refused_with_the_answered_header() {
        let checked = canary(&check_through("canary")).expect("the canary's answer");
        let Some(HttpResponse::Denied(denied)) = &checked.response.http_response else {
            panic!("the canary was let through");
        };
        assert_eq!(denied.status.as_ref().unwrap().code, 403);
        assert_eq!(answer_of(&checked.response), Some("canary"));
        assert_eq!(checked.decided.by, "canary");
        assert_eq!(checked.session, None);
        assert!(canary(&check_through("0195d3a0-0000-7000-8000-000000000000")).is_none());
    }

    fn request(method: &str, headers: &[(&str, &str)], body: &[u8]) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            host: "example.com".into(),
            path: "/".into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            body: body.to_vec(),
            body_truncated: false,
        }
    }

    /// A model request's `traceparent` links the session's running turn to the agent's trace; another host's doesn't.
    #[test]
    fn a_model_request_links_the_turn_to_the_agent_s_trace() {
        let (traces, exporter) = sloppod_observe::traces::Traces::in_memory();
        let session = uuid::Uuid::now_v7();
        let mut turn = traces.turn(session);
        turn.send();
        let agent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let other = "00-1af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let model = Decided::new(Verdict::Allow, "model-anthropic");
        agent_seen(
            &traces,
            session,
            &model,
            &request("POST", &[("traceparent", agent)], b""),
        );
        // Again, the same trace: linked once.
        agent_seen(
            &traces,
            session,
            &model,
            &request("POST", &[("traceparent", agent)], b""),
        );
        agent_seen(
            &traces,
            session,
            &Decided::new(Verdict::Allow, "github"),
            &request("GET", &[("traceparent", other)], b""),
        );
        agent_seen(&traces, session, &model, &request("POST", &[], b""));
        drop(turn);
        let spans = exporter.get_finished_spans().unwrap();
        let prompt = spans.iter().find(|s| s.name == "sloppod.prompt").unwrap();
        let linked: Vec<String> = prompt
            .links
            .iter()
            .map(|link| link.span_context.trace_id().to_string())
            .collect();
        assert_eq!(linked, ["0af7651916cd43dd8448eb211c80319c"]);
    }

    /// `web:read` lets through a `GET` or `HEAD` with no body and no upgrade to a public address, with the agent's own
    /// headers, `Authorization` included, untouched.
    #[test]
    fn web_read_reads_public_addresses_only() {
        let public = Some("93.184.215.14".parse().unwrap());
        let allowed = |decision: Decision| match decision {
            Decision::Allow {
                set_headers,
                remove_headers,
            } => set_headers.is_empty() && remove_headers.is_empty(),
            Decision::Deny { .. } => false,
        };
        let token = [("authorization", "Bearer from-the-registry")];
        assert!(allowed(read_only(&request("GET", &token, b""), public)));
        assert!(allowed(read_only(
            &request("HEAD", &[("content-length", "0")], b""),
            public
        )));
        for refused in [
            request("POST", &[], b""),
            request("PUT", &[], b"x"),
            request("GET", &[], b"x"),
            request("GET", &[("content-length", "3")], b""),
            request("GET", &[("transfer-encoding", "chunked")], b""),
            request("GET", &[("upgrade", "websocket")], b""),
        ] {
            assert!(!allowed(read_only(&refused, public)), "{refused:?}");
        }
        let mut truncated = request("GET", &[], b"");
        truncated.body_truncated = true;
        assert!(!allowed(read_only(&truncated, public)));
        for private in [
            "10.255.255.1",
            "127.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
        ] {
            assert!(
                !allowed(read_only(
                    &request("GET", &[], b""),
                    Some(private.parse().unwrap())
                )),
                "{private}"
            );
        }
        assert!(!allowed(read_only(&request("GET", &[], b""), None)));
    }

    #[test]
    fn a_plain_request_is_marked_by_its_listener() {
        let mut check = check_through("0195d3a0-0000-7000-8000-000000000000");
        assert!(!plain(&check));
        check
            .attributes
            .as_mut()
            .unwrap()
            .context_extensions
            .insert("plain".into(), "true".into());
        assert!(plain(&check));
    }
}
