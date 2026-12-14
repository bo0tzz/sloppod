//! Serves the runtime's session endpoints (MCP, memory, an endpoint model's inference, telemetry) to the agent on
//! localhost, attaching the pod's ServiceAccount token to every request, so the runtime knows which session is calling
//! from the pod's own identity (#196) rather than from its IP. Requests go to the replica the link is on, or to the Service
//! while it's down (ADR 38).

use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use sloppod_protocol::link::LOCAL_PROXY;

#[derive(Clone)]
struct Proxy {
    runtime: crate::linked::Runtime,
    token_file: PathBuf,
    http: reqwest::Client,
}

/// Binds the local address; the agent is only pointed here once this has worked.
pub async fn bind() -> anyhow::Result<tokio::net::TcpListener> {
    Ok(tokio::net::TcpListener::bind(LOCAL_PROXY).await?)
}

/// Serves until the supervisor exits. Streams both ways: MCP uses server-sent events.
pub async fn serve(
    listener: tokio::net::TcpListener,
    runtime: crate::linked::Runtime,
    token_file: PathBuf,
) -> anyhow::Result<()> {
    let proxy = Proxy {
        runtime,
        token_file,
        http: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?,
    };
    let app = Router::new()
        .route("/mcp", any(forward))
        .route("/memini", any(forward))
        .route("/memini/{*rest}", any(forward))
        .route("/servers/{*rest}", any(forward))
        .route("/inference/{*rest}", any(forward))
        .route("/otlp/{*rest}", any(forward))
        .with_state(proxy);
    axum::serve(listener, app).await?;
    Ok(())
}

async fn forward(State(proxy): State<Proxy>, request: Request) -> Response {
    match send(&proxy, request).await {
        Ok(response) => response,
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            format!("sloppod: the runtime isn't reachable: {e:#}\n"),
        )
            .into_response(),
    }
}

fn hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

async fn send(proxy: &Proxy, request: Request) -> anyhow::Result<Response> {
    // Read each time: the kubelet rotates it on disk.
    let token = tokio::fs::read_to_string(&proxy.token_file).await?;
    let (parts, body) = request.into_parts();
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let mut upstream = proxy
        .http
        .request(parts.method, format!("{}{path}", proxy.runtime.url()));
    for (name, value) in &parts.headers {
        // The agent's own credential (memini's client sends a placeholder) never goes on; the pod's does.
        if hop_by_hop(name)
            || name == header::HOST
            || name == header::CONTENT_LENGTH
            || name == header::AUTHORIZATION
        {
            continue;
        }
        upstream = upstream.header(name, value);
    }
    let response = upstream
        .bearer_auth(token.trim())
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await?;
    let mut proxied = Response::builder().status(response.status());
    for (name, value) in response.headers() {
        if !hop_by_hop(name) && name != header::CONTENT_LENGTH {
            proxied = proxied.header(name, value);
        }
    }
    Ok(proxied.body(Body::from_stream(response.bytes_stream()))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake runtime replica that answers every request with its name and the token it was given.
    async fn replica(name: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/{*rest}",
            any(move |request: Request| async move {
                let token = request
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                format!("{name} {} {token}", request.uri().path())
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn requests_go_to_the_linked_replica_and_to_the_service_while_unlinked() {
        let (service, owner) = (replica("service").await, replica("owner").await);
        let token = std::env::temp_dir().join(format!("proxy-token-{}", std::process::id()));
        std::fs::write(&token, "pod-token\n").unwrap();
        let runtime = crate::linked::Runtime::new(&service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, runtime.clone(), token.clone()));
        let get = |path: &'static str| {
            let local = local.clone();
            async move {
                reqwest::get(format!("{local}{path}"))
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            }
        };

        assert_eq!(get("/mcp").await, "service /mcp Bearer pod-token");
        runtime.link(Some(&owner));
        assert_eq!(
            get("/inference/v1/messages").await,
            "owner /inference/v1/messages Bearer pod-token"
        );
        assert_eq!(get("/memini").await, "owner /memini Bearer pod-token");
        runtime.unlink();
        assert_eq!(
            get("/otlp/v1/traces").await,
            "service /otlp/v1/traces Bearer pod-token"
        );
        std::fs::remove_file(token).unwrap();
    }
}
