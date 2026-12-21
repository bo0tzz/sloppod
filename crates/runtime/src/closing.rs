//! Closing the runtime's servers as it stops (ADR 38, "Deploys"): only once it has drained, and no sooner than
//! [`LINGER`] after `SIGTERM`, so the proxies in front of it have stopped sending it requests; then letting the
//! requests in flight finish, for up to [`CLOSE`].

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::watch;

/// How long a stopping replica keeps accepting requests after `SIGTERM`, at least: its readiness fails at once, and
/// the endpoint's removal takes about this long to reach Envoy Gateway and Cilium, which send it requests until then.
pub const LINGER: Duration = Duration::from_secs(8);

/// How long the servers' requests in flight have to finish once they stop accepting. Websockets (`/acp`, the
/// supervisors' links) aren't waited for: the drain's go-away and hand-off have ended them.
pub const CLOSE: Duration = Duration::from_secs(5);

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
    async fn a_request_in_flight_when_the_servers_close_finishes_and_no_new_one_is_accepted() {
        let entered = Arc::new(Notify::new());
        let app = Router::new().route(
            "/slow",
            get({
                let entered = entered.clone();
                move || async move {
                    entered.notify_one();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    "finished"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (close, closed) = channel();
        let server = tokio::spawn(serve(listener, app, closed));

        let client = reqwest::Client::new();
        let request = tokio::spawn({
            let client = client.clone();
            async move { client.get(format!("http://{addr}/slow")).send().await }
        });
        entered.notified().await;
        close.close();

        let response = request
            .await
            .unwrap()
            .expect("the request in flight was cut");
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "finished");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server didn't stop once its request finished")
            .unwrap()
            .unwrap();
        assert!(
            reqwest::Client::new()
                .get(format!("http://{addr}/slow"))
                .send()
                .await
                .is_err(),
            "a closed server accepted a new request"
        );
    }
}
