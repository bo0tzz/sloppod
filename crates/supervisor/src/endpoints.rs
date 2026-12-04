//! The endpoints the agent connects to as it starts (`Launch::wait_for`). An MCP client that finds a server down when
//! it starts runs without it from then on, so the agent is started once they answer, or after a while without them,
//! and restarted once they do (#323).

use std::time::Duration;

use sloppod_protocol::link::Endpoint;
use tokio::sync::watch;

/// How long the agent's start waits for its endpoints.
pub const WAIT: Duration = Duration::from_secs(120);
/// How often they're tried meanwhile.
pub const WAIT_EVERY: Duration = Duration::from_secs(5);
/// How often the ones the agent started without are tried after that.
pub const WATCH_EVERY: Duration = Duration::from_secs(15);
/// How long one try waits for an answer.
const TRY_FOR: Duration = Duration::from_secs(10);

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(TRY_FOR)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// Whether an endpoint answers: anything but a gateway's word that what's behind it can't be reached. A server that
/// wants credentials, or doesn't serve `GET`, answers; only its headers are waited for.
async fn answers(client: &reqwest::Client, url: &str) -> bool {
    match client.get(url).send().await {
        Ok(response) => !matches!(response.status().as_u16(), 502..=504),
        Err(_) => false,
    }
}

/// Those of `endpoints` that don't answer now.
pub async fn down(client: &reqwest::Client, endpoints: &[Endpoint]) -> Vec<Endpoint> {
    let tries = endpoints.iter().map(|endpoint| async move {
        (!answers(client, &endpoint.url).await).then(|| endpoint.clone())
    });
    futures::future::join_all(tries)
        .await
        .into_iter()
        .flatten()
        .collect()
}

pub fn names(endpoints: &[Endpoint]) -> String {
    endpoints
        .iter()
        .map(|e| e.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Tries `missing` every `every` until they all answer, then says so. Stops when no one is listening any more, i.e.
/// the agent that started without them has gone.
pub fn watch(
    client: reqwest::Client,
    mut missing: Vec<Endpoint>,
    every: Duration,
) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = tx.closed() => return,
            }
            missing = down(&client, &missing).await;
            if missing.is_empty() {
                tracing::info!("the endpoints the agent started without answer now");
                let _ = tx.send(true);
                return;
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};

    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;

    use super::*;

    /// A server whose `/` answers with whatever status `status` holds.
    async fn server(status: Arc<AtomicU16>) -> String {
        let app = Router::new().route(
            "/",
            get(move || {
                let status = status.clone();
                async move { StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap() }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/")
    }

    fn endpoint(name: &str, url: &str) -> Endpoint {
        Endpoint {
            name: name.into(),
            url: url.into(),
        }
    }

    #[tokio::test]
    async fn an_endpoint_answers_unless_its_gateway_says_it_cant_reach_it() {
        let status = Arc::new(AtomicU16::new(405));
        let url = server(status.clone()).await;
        let client = client();
        // Nothing listens on port 9 of the loopback.
        let closed = endpoint("closed", "http://127.0.0.1:9/");
        for (code, up) in [
            (405, true),
            (401, true),
            (200, true),
            (502, false),
            (503, false),
        ] {
            status.store(code, Ordering::SeqCst);
            let down = down(&client, &[endpoint("server", &url), closed.clone()]).await;
            let mut expected = Vec::new();
            if !up {
                expected.push(endpoint("server", &url));
            }
            expected.push(closed.clone());
            assert_eq!(down, expected, "status {code}");
        }
    }

    #[tokio::test]
    async fn the_watch_says_when_the_missing_endpoints_answer() {
        let status = Arc::new(AtomicU16::new(502));
        let url = server(status.clone()).await;
        let mut up = watch(
            client(),
            vec![endpoint("memini", &url)],
            Duration::from_millis(20),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!*up.borrow());
        status.store(404, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), up.wait_for(|up| *up))
            .await
            .expect("told in time")
            .unwrap();
    }
}
