//! A server span for each request a user makes to the runtime's API, by OTel's HTTP semantic conventions: its method,
//! its route as the router's template (never the raw path, whose ids would explode the routes' cardinality), its status
//! and who made it. Nothing else of the request goes on it: no query string, body, header, cookie or token.
//!
//! A request with a W3C `traceparent` joins that trace; one without starts its own. Handlers read the span
//! ([`Request`]) to link what they start to it.

use std::convert::Infallible;

use axum::extract::{FromRequestParts, MatchedPath, State};
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::trace::{SpanContext, SpanKind, Status, TraceContextExt, Tracer as _};
use opentelemetry::{Context, KeyValue};

use super::{Traces, traceparent};

/// The span of the request being handled, or nothing when traces are off or the route isn't traced.
#[derive(Clone, Default)]
pub struct Request(Option<Context>);

impl Request {
    /// Who made the request, once the runtime knows.
    pub fn set_user(&self, user: &str) {
        if let Some(context) = &self.0 {
            context
                .span()
                .set_attribute(KeyValue::new("enduser.id", user.to_owned()));
        }
    }

    /// Its context, for what it starts to link to.
    pub fn context(&self) -> Option<SpanContext> {
        self.0
            .as_ref()
            .map(|context| context.span().span_context().clone())
    }

    /// Its context as a W3C `traceparent`, to keep or to send on.
    pub fn traceparent(&self) -> Option<String> {
        self.0.as_ref().and_then(traceparent)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Request {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(parts.extensions.get::<Self>().cloned().unwrap_or_default())
    }
}

/// The method as the conventions name it: one they don't know is `_OTHER`, so a client can't make up names.
fn method(method: &axum::http::Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "OPTIONS" => "OPTIONS",
        "CONNECT" => "CONNECT",
        "TRACE" => "TRACE",
        _ => "_OTHER",
    }
}

/// Traces each request to the routes it's a route layer of (`Router::route_layer`), where the matched route is known.
pub async fn layer(
    State(traces): State<Traces>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    let Some(inner) = &traces.0 else {
        return next.run(request).await;
    };
    let method = method(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    let mut attributes = vec![KeyValue::new("http.request.method", method)];
    let name = match &route {
        Some(route) => {
            attributes.push(KeyValue::new("http.route", route.clone()));
            format!("{method} {route}")
        }
        None => method.to_owned(),
    };
    let parent = super::from_headers(request.headers())
        .map(|caller| Context::new().with_remote_span_context(caller))
        .unwrap_or_default();
    let span = inner
        .tracer
        .span_builder(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attributes)
        .start_with_context(&inner.tracer, &parent);
    let context = Context::new().with_span(span);
    request
        .extensions_mut()
        .insert(Request(Some(context.clone())));
    let response = next.run(request).await;
    let span = context.span();
    let status = response.status();
    span.set_attribute(KeyValue::new(
        "http.response.status_code",
        i64::from(status.as_u16()),
    ));
    if status.is_server_error() {
        span.set_attribute(KeyValue::new("error.type", status.as_u16().to_string()));
        span.set_status(Status::error(""));
    }
    span.end();
    response
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::routing::get;
    use opentelemetry::Value;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
    use tower::ServiceExt as _;

    use super::*;

    /// A router laid out as the runtime's: the API nested, traced as a route layer, and a fallback for the UI's files.
    fn app(traces: &Traces) -> Router {
        let api = Router::new()
            .route(
                "/sessions/{id}",
                get(|request: Request| async move {
                    request.set_user("dev");
                    "ok"
                }),
            )
            .route(
                "/broken",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "no") }),
            );
        Router::new()
            .nest("/api/v1", api)
            .route_layer(axum::middleware::from_fn_with_state(traces.clone(), layer))
            .route("/healthz", get(|| async { "ok" }))
            .fallback(|| async { "a file" })
    }

    async fn send(traces: &Traces, request: axum::http::Request<Body>) -> StatusCode {
        app(traces).oneshot(request).await.unwrap().status()
    }

    fn get_request(uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::get(uri).body(Body::empty()).unwrap()
    }

    fn spans(exporter: &InMemorySpanExporter) -> Vec<SpanData> {
        exporter.get_finished_spans().unwrap()
    }

    fn attribute<'a>(span: &'a SpanData, key: &str) -> Option<&'a Value> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| &kv.value)
    }

    #[tokio::test]
    async fn a_request_is_a_server_span_named_by_its_route() {
        let (traces, exporter) = Traces::in_memory();
        let id = uuid::Uuid::new_v4();
        let status = send(&traces, get_request(&format!("/api/v1/sessions/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        let spans = spans(&exporter);
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.name, "GET /api/v1/sessions/{id}");
        assert_eq!(span.span_kind, SpanKind::Server);
        assert_eq!(span.status, Status::Unset);
        assert_eq!(
            attribute(span, "http.request.method"),
            Some(&Value::from("GET"))
        );
        assert_eq!(
            attribute(span, "http.route"),
            Some(&Value::from("/api/v1/sessions/{id}"))
        );
        assert_eq!(
            attribute(span, "http.response.status_code"),
            Some(&Value::I64(200))
        );
        assert_eq!(attribute(span, "enduser.id"), Some(&Value::from("dev")));
        assert!(
            span.attributes
                .iter()
                .all(|kv| !kv.value.as_str().contains(&id.to_string())),
            "the raw path stays off the span"
        );
        assert_eq!(span.parent_span_id, opentelemetry::trace::SpanId::INVALID);
    }

    #[tokio::test]
    async fn a_server_error_is_an_error() {
        let (traces, exporter) = Traces::in_memory();
        let status = send(&traces, get_request("/api/v1/broken")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let spans = spans(&exporter);
        let span = &spans[0];
        assert!(matches!(span.status, Status::Error { .. }));
        assert_eq!(
            attribute(span, "http.response.status_code"),
            Some(&Value::I64(500))
        );
        assert_eq!(attribute(span, "error.type"), Some(&Value::from("500")));
    }

    #[tokio::test]
    async fn nothing_of_the_request_but_its_route_goes_on_the_span() {
        let (traces, exporter) = Traces::in_memory();
        let request = axum::http::Request::get("/api/v1/sessions/abc?token=secret-query")
            .header("authorization", "Bearer secret-header")
            .header("cookie", "session=secret-cookie")
            .header("x-forwarded-user", "secret-user-header")
            .body(Body::empty())
            .unwrap();
        send(&traces, request).await;
        let spans = spans(&exporter);
        let span = &spans[0];
        let written = format!("{} {:?} {:?}", span.name, span.attributes, span.events);
        assert!(!written.contains("secret"), "{written}");
        assert!(!written.contains("abc"), "{written}");
    }

    #[tokio::test]
    async fn a_request_with_a_traceparent_joins_its_trace() {
        let (traces, exporter) = Traces::in_memory();
        let caller = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let request = axum::http::Request::get("/api/v1/sessions/abc")
            .header("traceparent", caller)
            .body(Body::empty())
            .unwrap();
        send(&traces, request).await;
        let spans = spans(&exporter);
        let span = &spans[0];
        let caller = super::super::remote(caller).unwrap();
        assert_eq!(span.span_context.trace_id(), caller.trace_id());
        assert_eq!(span.parent_span_id, caller.span_id());
    }

    #[tokio::test]
    async fn probes_and_the_uis_files_arent_traced() {
        let (traces, exporter) = Traces::in_memory();
        send(&traces, get_request("/healthz")).await;
        send(&traces, get_request("/sessions/abc")).await;
        assert!(spans(&exporter).is_empty());
    }

    #[tokio::test]
    async fn without_traces_requests_go_through_untouched() {
        let traces = Traces::default();
        let status = send(&traces, get_request("/api/v1/sessions/abc")).await;
        assert_eq!(status, StatusCode::OK);
    }
}
