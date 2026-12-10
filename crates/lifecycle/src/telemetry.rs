//! Sessions' OpenTelemetry (#487): agents export their metrics, logs and traces to the runtime's sessions port, the
//! way they reach the rest of the runtime, and the runtime forwards each signal to where the deployment collects it.
//! A session pod gets no egress route of its own for it.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_ENCODING, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use sloppod_contracts::MetricExport;
pub use sloppod_observe::telemetry::*;
use uuid::Uuid;

use crate::{AppState, db};

/// Batches are small, but a backlog after a network blip comes in one request.
const MAX_BODY: usize = 16 << 20;

/// The resource a session's export of `signal` is stamped with: [`session_resource`], and on metrics the account the
/// session spends now (`sloppod.credential.id`), so autopilot can read what each account's sessions spend
/// (`crate::autopilot::pace`).
async fn forwarded_resource(
    state: &AppState,
    session: Uuid,
    signal: Signal,
) -> sqlx::Result<Option<Vec<(String, String)>>> {
    let Some(mut resource) = session_resource(&state.db, session, &state.texts).await? else {
        return Ok(None);
    };
    if signal == Signal::Metrics
        && let Some(row) = db::get_session(&state.db, session).await?
        && let Some(account) = account(state, &row).await?
    {
        resource.push(("sloppod.credential.id".to_owned(), account.to_string()));
    }
    Ok(Some(resource))
}

/// The usage-limited account a session spends now, unless it's on an endpoint.
pub async fn account(state: &AppState, session: &db::SessionRow) -> sqlx::Result<Option<Uuid>> {
    if crate::endpoint::EndpointModel::parse(session.model.as_deref().unwrap_or_default()).is_some()
    {
        return Ok(None);
    }
    let Some(agent) = state.agents.get(&session.agent) else {
        return Ok(None);
    };
    let kind = agent.credential().kind;
    Ok(state
        .credentials
        .used(&session.context(), &kind)
        .await?
        .map(|credential| credential.id))
}

/// Forwards a session's OTLP export to where the deployment collects that signal, stamped with the session's
/// resource ([`stamp`]). Only OTLP/HTTP's protobuf encoding, uncompressed, can be stamped, which is what the agents
/// are set up to send.
pub async fn proxy(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(signal): Path<String>,
    request: Request,
) -> Response {
    let Some(signal) = Signal::parse(&signal) else {
        return (StatusCode::NOT_FOUND, "sloppod: no such OTLP signal\n").into_response();
    };
    let Some(upstream) = signal.upstream(&state.config.otlp) else {
        return (
            StatusCode::NOT_FOUND,
            format!("sloppod: {} aren't collected here\n", signal.name()),
        )
            .into_response();
    };
    let Some(session) = crate::identity::calling_session(&state, request.headers()).await else {
        return (
            StatusCode::FORBIDDEN,
            "sloppod: telemetry is only for session pods\n",
        )
            .into_response();
    };
    let headers = request.headers();
    let protobuf = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/x-protobuf"));
    let encoded = headers
        .get(CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"));
    if !protobuf || encoded {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "sloppod: telemetry has to be uncompressed OTLP protobuf (http/protobuf)\n",
        )
            .into_response();
    }
    let resource = match forwarded_resource(&state, session, signal).await {
        Ok(Some(resource)) => resource,
        Ok(None) => {
            return (StatusCode::FORBIDDEN, "sloppod: no such session\n").into_response();
        }
        Err(e) => {
            tracing::warn!(%session, error = %e, "reading a session for its telemetry");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "sloppod: couldn't read the session\n",
            )
                .into_response();
        }
    };
    let (parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(body) => body,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("sloppod: reading the export: {e}\n"),
            )
                .into_response();
        }
    };
    let adapter = resource
        .iter()
        .find(|(key, _)| key == "sloppod.agent")
        .and_then(|(_, agent)| state.agents.get(agent));
    let exported = |name: &str| {
        adapter
            .as_ref()
            .map_or(MetricExport::Whole, |a| a.exported_metric(name))
    };
    let body = match stamp::stamp(signal, &body, &resource, exported) {
        Ok(body) => body,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("sloppod: not an OTLP {} export: {e}\n", signal.name()),
            )
                .into_response();
        }
    };
    match forward(&state, upstream, parts, body).await {
        Ok(response) => response,
        Err(e) => {
            tracing::debug!(%peer, signal = signal.name(), error = %format!("{e:#}"), "forwarding telemetry");
            (
                StatusCode::BAD_GATEWAY,
                format!("sloppod: the telemetry collector isn't reachable: {e:#}\n"),
            )
                .into_response()
        }
    }
}

async fn forward(
    state: &AppState,
    upstream: &str,
    parts: axum::http::request::Parts,
    body: Vec<u8>,
) -> anyhow::Result<Response> {
    crate::proxy::forward(
        &crate::proxy::HTTP,
        crate::proxy::Forward {
            method: parts.method,
            headers: &parts.headers,
            url: upstream,
            body: body.into(),
            set: Vec::new(),
            // The pod's own token, which the supervisor attached, isn't the collector's business.
            remove: vec!["authorization".to_owned()],
            identity: &state.config.identity_headers(),
        },
    )
    .await
}
