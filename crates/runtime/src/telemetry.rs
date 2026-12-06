//! Sessions' OpenTelemetry (#487): agents export their metrics, logs and traces to the runtime's sessions port, the
//! way they reach the rest of the runtime, and the runtime forwards each signal to where the deployment collects it.
//! A session pod gets no egress route of its own for it.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_ENCODING, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use sloppod_contracts::{SessionRole, TelemetryContext};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::Otlp;
use crate::texts::Texts;
use crate::{AppState, db};

mod stamp;

pub(crate) use stamp::TEMPORALITY;

/// Where sessions send OTLP on the runtime's sessions port: `/otlp/v1/<signal>`, OTLP/HTTP's own paths.
pub const PREFIX: &str = "/otlp";

/// Batches are small, but a backlog after a network blip comes in one request.
const MAX_BODY: usize = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    Metrics,
    Logs,
    Traces,
}

impl Signal {
    const ALL: [Signal; 3] = [Signal::Metrics, Signal::Logs, Signal::Traces];

    fn name(self) -> &'static str {
        match self {
            Signal::Metrics => "metrics",
            Signal::Logs => "logs",
            Signal::Traces => "traces",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// Where the deployment collects it, or `None` when it doesn't.
    pub(crate) fn upstream(self, otlp: &Otlp) -> Option<&str> {
        match self {
            Signal::Metrics => otlp.metrics.as_deref(),
            Signal::Logs => otlp.logs.as_deref(),
            Signal::Traces => otlp.traces.as_deref(),
        }
        .map(str::trim)
        .filter(|url| !url.is_empty())
    }
}

/// What the agent is told about telemetry: an endpoint under `endpoints` for each collected signal, and the session's
/// resource attributes. `None` when the deployment collects nothing.
pub fn context(
    otlp: &Otlp,
    session: &db::SessionRow,
    work_items: &[Uuid],
    texts: &Texts,
    endpoints: &str,
) -> Option<TelemetryContext> {
    let endpoint = |signal: Signal| {
        signal
            .upstream(otlp)
            .map(|_| format!("{endpoints}{PREFIX}/v1/{}", signal.name()))
    };
    let context = TelemetryContext {
        metrics: endpoint(Signal::Metrics),
        logs: endpoint(Signal::Logs),
        traces: endpoint(Signal::Traces),
        resource: resource(session, work_items, texts),
    };
    (context.metrics.is_some() || context.logs.is_some() || context.traces.is_some())
        .then_some(context)
}

/// The attributes every signal from the session carries, so its tokens, time and tools can be summed by session,
/// owner, kind, model, work item, or the version of the session prompt and tools it was given (#564). The work items
/// are those linked when the agent started.
pub(crate) fn resource(
    session: &db::SessionRow,
    work_items: &[Uuid],
    texts: &Texts,
) -> Vec<(String, String)> {
    let kind = match session.role() {
        SessionRole::Work => "work",
        SessionRole::SubSession { .. } => "sub-session",
        SessionRole::Review => "review",
        SessionRole::Utility => "utility",
    };
    let mut resource = vec![
        ("service.namespace", "sloppod".to_owned()),
        ("sloppod.session.id", session.id.to_string()),
        ("sloppod.session.owner", session.owner.clone()),
        ("sloppod.session.kind", kind.to_owned()),
        ("sloppod.agent", session.agent.clone()),
    ];
    if let Some(parent) = session.parent_id {
        resource.push(("sloppod.session.parent", parent.to_string()));
    }
    if let Some(model) = &session.model {
        resource.push(("sloppod.model", model.clone()));
    }
    if !work_items.is_empty() {
        // Not commas: those would need percent-encoding, which not every agent's SDK decodes.
        let ids: Vec<String> = work_items.iter().map(Uuid::to_string).collect();
        resource.push(("sloppod.work_items", ids.join("|")));
    }
    resource.extend(texts.resource());
    resource
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// [`resource`] for the session with this id, with the work items linked to it now; `None` if there's no such
/// session.
pub(crate) async fn session_resource(
    db: &PgPool,
    session: Uuid,
    texts: &Texts,
) -> sqlx::Result<Option<Vec<(String, String)>>> {
    let Some(row) = db::get_session(db, session).await? else {
        return Ok(None);
    };
    let work_items: Vec<Uuid> = crate::work::agent::linked(db, &row.context())
        .await
        .into_iter()
        .map(|(id, ..)| id)
        .collect();
    Ok(Some(resource(&row, &work_items, texts)))
}

/// The `sloppod.*` attributes of [`session_resource`], which the runtime's own events and spans about the session carry;
/// only its id when it can't be read.
pub(crate) async fn session_attributes(
    db: &PgPool,
    session: Uuid,
    texts: &Texts,
) -> Vec<(String, String)> {
    match session_resource(db, session, texts).await {
        Ok(Some(resource)) => resource
            .into_iter()
            .filter(|(key, _)| key.starts_with("sloppod."))
            .collect(),
        Ok(None) => vec![("sloppod.session.id".to_owned(), session.to_string())],
        Err(e) => {
            tracing::warn!(%session, error = %e, "reading a session's attributes");
            vec![("sloppod.session.id".to_owned(), session.to_string())]
        }
    }
}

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
        && let Some(account) = crate::metrics::account(state, &row).await?
    {
        resource.push(("sloppod.credential.id".to_owned(), account.to_string()));
    }
    Ok(Some(resource))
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
    let Some(session) =
        crate::identity::calling_session(&state, request.headers(), peer.ip()).await
    else {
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
    let body = match stamp::stamp(signal, &body, &resource) {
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
            user_header: &state.config.user_header,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn otlp(metrics: Option<&str>, logs: Option<&str>, traces: Option<&str>) -> Otlp {
        Otlp {
            metrics: metrics.map(str::to_owned),
            logs: logs.map(str::to_owned),
            traces: traces.map(str::to_owned),
        }
    }

    fn session(parent: Option<Uuid>) -> db::SessionRow {
        let mut session = db::SessionRow::for_test(Uuid::now_v7(), "bo0tzz");
        session.parent_id = parent;
        session.model = Some("opus".into());
        session
    }

    #[test]
    fn nothing_is_collected_without_an_endpoint() {
        assert!(
            context(
                &Otlp::default(),
                &session(None),
                &[],
                &Texts::default(),
                "http://127.0.0.1:7071"
            )
            .is_none()
        );
        assert!(
            context(
                &otlp(None, Some(" "), None),
                &session(None),
                &[],
                &Texts::default(),
                "http://127.0.0.1:7071"
            )
            .is_none()
        );
    }

    #[test]
    fn each_configured_signal_goes_through_the_runtime() {
        let context = context(
            &otlp(Some("http://vm:8428/opentelemetry/v1/metrics"), None, None),
            &session(None),
            &[],
            &Texts::default(),
            "http://127.0.0.1:7071",
        )
        .unwrap();
        assert_eq!(
            context.metrics.as_deref(),
            Some("http://127.0.0.1:7071/otlp/v1/metrics")
        );
        assert_eq!(context.logs, None);
        assert_eq!(context.traces, None);
    }

    #[test]
    fn the_resource_names_the_session() {
        let parent = Uuid::now_v7();
        let items = [Uuid::now_v7(), Uuid::now_v7()];
        let session = session(Some(parent));
        let texts = Texts {
            session: "5e55".into(),
            tools: "7001".into(),
            judge: "j".into(),
            review: "r".into(),
            version: Some("0.1.2".into()),
        };
        let context = context(
            &otlp(None, None, Some("http://vt/insert/opentelemetry/v1/traces")),
            &session,
            &items,
            &texts,
            "http://127.0.0.1:7071",
        )
        .unwrap();
        let resource: std::collections::HashMap<_, _> = context.resource.into_iter().collect();
        assert_eq!(resource["sloppod.session.id"], session.id.to_string());
        assert_eq!(resource["sloppod.session.owner"], "bo0tzz");
        assert_eq!(resource["sloppod.session.parent"], parent.to_string());
        assert_eq!(resource["sloppod.session.kind"], "sub-session");
        assert_eq!(resource["sloppod.agent"], "claude-code");
        assert_eq!(resource["sloppod.model"], "opus");
        assert_eq!(
            resource["sloppod.work_items"],
            format!("{}|{}", items[0], items[1])
        );
        // The texts the agent is given; the judge and the reviewer are named on the runtime's events instead.
        assert_eq!(resource["sloppod.prompt.session"], "5e55");
        assert_eq!(resource["sloppod.prompt.tools"], "7001");
        assert_eq!(resource["sloppod.version"], "0.1.2");
        assert!(!resource.contains_key("sloppod.prompt.judge"));
    }
}
