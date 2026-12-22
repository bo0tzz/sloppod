//! Closing the runtime's servers as it stops (ADR 38, "Deploys"): only once it has drained, and no sooner than
//! [`LINGER`] after `SIGTERM`, so the proxies in front of it have stopped sending it requests; then letting the
//! requests in flight finish, waiting for them for up to [`CLOSE`].

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::Instant;

/// How long a stopping replica keeps accepting requests after `SIGTERM`, at least: its readiness fails at once, and
/// the endpoint's removal takes about this long to reach Envoy Gateway and Cilium, which send it requests until then.
pub const LINGER: Duration = Duration::from_secs(8);

/// How long the runtime waits, at most, for the servers' requests in flight once they stop accepting; what's still open
/// then goes on until the process exits. Websockets (`/acp`,
/// the supervisors' links) aren't waited for: the drain's go-away and hand-off have ended them.
pub const CLOSE: Duration = Duration::from_secs(5);

/// How long after `SIGTERM` the wait for the servers ends at the latest, whatever is left of [`CLOSE`]: the pod's grace
/// period is 75 s, and deregistering and sending the last traces (up to 10 s) come after it.
const CLOSED_BY: Duration = Duration::from_secs(62);

/// When the wait for the servers ends, for a stop that began at `signalled` and whose drain has just finished.
pub fn close_by(signalled: Instant) -> Instant {
    (Instant::now() + CLOSE).min(signalled + CLOSED_BY)
}

/// Tells the servers to close.
pub struct Close(watch::Sender<bool>);

/// What a server waits on to close.
#[derive(Clone)]
pub struct Closed(watch::Receiver<bool>);

pub fn channel() -> (Close, Closed) {
    let (close, closed) = watch::channel(false);
    (Close(close), Closed(closed))
}

impl Close {
    pub fn close(&self) {
        self.0.send_replace(true);
    }
}

impl Closed {
    pub async fn wait(mut self) {
        // A dropped sender closes too.
        let _ = self.0.wait_for(|closed| *closed).await;
    }
}

/// Serves `app` until `closed`, then stops accepting and returns once the requests in flight have finished.
pub fn serve(
    listener: TcpListener,
    app: Router,
    closed: Closed,
) -> impl Future<Output = std::io::Result<()>> + Send + 'static {
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(closed.wait());
    std::future::IntoFuture::into_future(server)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::routing::get;
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn the_servers_refuse_new_connections_once_closed_and_finish_the_requests_in_flight() {
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let app = Router::new().route(
            "/slow",
            get({
                let (entered, release) = (entered.clone(), release.clone());
                move || async move {
                    entered.notify_one();
                    release.notified().await;
                    "finished"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (close, closed) = channel();
        let mut server = tokio::spawn(serve(listener, app, closed));

        let request = tokio::spawn(async move {
            reqwest::Client::new()
                .get(format!("http://{addr}/slow"))
                .send()
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the request never reached its handler");
        close.close();

        // While the request in flight is still held, the listener is already gone.
        tokio::time::timeout(Duration::from_secs(5), async {
            while tokio::net::TcpStream::connect(addr).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a closed server still accepts new connections");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut server)
                .await
                .is_err(),
            "the server stopped before its request in flight finished"
        );

        release.notify_one();
        let response = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("the request in flight never finished")
            .unwrap()
            .expect("the request in flight was cut");
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "finished");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server didn't stop once its request finished")
            .unwrap()
            .unwrap();
    }
}
