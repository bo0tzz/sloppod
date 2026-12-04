//! Sessions' OpenTelemetry (#487): agents export their metrics, logs and traces to the runtime's sessions port, the
//! way they reach the rest of the runtime, and the runtime forwards each signal to where the deployment collects it.
//! A session pod gets no egress route of its own for it.

use std::net::SocketAddr;

use anyhow::Context;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use sloppod_contracts::{SessionRole, TelemetryContext};
use uuid::Uuid;

use crate::config::Otlp;
use crate::texts::Texts;
use crate::{AppState, db};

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

/// Forwards a session's OTLP export to where the deployment collects that signal.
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
    if crate::identity::calling_session(&state, request.headers(), peer.ip())
        .await
        .is_none()
    {
        return (
            StatusCode::FORBIDDEN,
            "sloppod: telemetry is only for session pods\n",
        )
            .into_response();
    }
    match forward(&state, upstream, request).await {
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

async fn forward(state: &AppState, upstream: &str, request: Request) -> anyhow::Result<Response> {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, MAX_BODY)
        .await
        .context("reading the request body")?;
    crate::proxy::forward(
        &crate::proxy::HTTP,
        crate::proxy::Forward {
            method: parts.method,
            headers: &parts.headers,
            url: upstream,
            body,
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
