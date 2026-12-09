//! Passing a preview request to the port in the session's pod, over a stream (ADR 34, "How bytes reach the pod"):
//! as HTTP/1.1 to `localhost:<port>`, without the login cookie, and back with the preview policy. Streams are kept
//! alive and pooled per session and port, so a page's many requests don't each cost a round trip to the pod. A
//! WebSocket upgrade gets a stream of its own, which carries the WebSocket's bytes both ways after the `101`.

use std::collections::HashMap;
use std::sync::{Mutex, Weak};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header};
use axum::response::Response;
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

use super::{COOKIE, Login, Previews, Unreachable};

/// A stream to a port in a session's pod.
pub type Io = Box<dyn ReadWrite>;

pub trait ReadWrite: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> ReadWrite for T {}

/// How long a stream waits in the pool for its next request.
const IDLE: Duration = Duration::from_secs(60);
/// How many idle streams the pool keeps for one port.
const KEEP: usize = 8;

type Key = (Uuid, u16);
/// Idle connections, each with when it stops being kept.
type Idle = Vec<(Instant, SendRequest<Body>)>;

/// Idle connections to sessions' ports, by session and port.
#[derive(Default)]
pub struct Pool {
    idle: Mutex<HashMap<Key, Idle>>,
}

impl Pool {
    fn take(&self, key: Key) -> Option<SendRequest<Body>> {
        let now = Instant::now();
        let mut idle = self.idle.lock().expect("pool lock");
        let senders = idle.get_mut(&key)?;
        let found = loop {
            let Some((until, sender)) = senders.pop() else {
                break None;
            };
            if until > now && sender.is_ready() {
                break Some(sender);
            }
        };
        if senders.is_empty() {
            idle.remove(&key);
        }
        found
    }

    /// Keeps a connection whose last answer is done, for the next request to its port, for a while.
    fn put(&self, key: Key, sender: SendRequest<Body>) {
        let mut idle = self.idle.lock().expect("pool lock");
        let senders = idle.entry(key).or_default();
        if senders.len() < KEEP {
            senders.push((Instant::now() + IDLE, sender));
        }
    }

    /// Closes the connections that have waited too long, every so often for as long as the previews server is up:
    /// one sweep for the pool, however many requests went through it.
    pub fn sweep(shared: Weak<super::Shared>) {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(IDLE / 4);
            loop {
                every.tick().await;
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let now = Instant::now();
                shared
                    .pool
                    .idle
                    .lock()
                    .expect("pool lock")
                    .retain(|_, senders| {
                        senders.retain(|(until, _)| *until > now);
                        !senders.is_empty()
                    });
            }
        });
    }

    #[cfg(test)]
    pub fn idle(&self, session: Uuid, port: u16) -> usize {
        self.idle
            .lock()
            .unwrap()
            .get(&(session, port))
            .map_or(0, Vec::len)
    }
}

/// The policy every response from a preview host carries: its fetches, loads and form posts stay on its own host,
/// and only the login's UI may frame it. The app's own policy, which browsers enforce as well, can only narrow it.
pub fn policy(ui_origin: &str) -> String {
    format!(
        "default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'; connect-src 'self'; form-action 'self'; \
         base-uri 'self'; webrtc 'block'; frame-ancestors {ui_origin}"
    )
}

/// Headers that belong to one connection, not passed on (RFC 9110, 7.6.1).
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
];

pub(super) fn is_upgrade(headers: &HeaderMap) -> bool {
    let connection_upgrade = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
    connection_upgrade && headers.contains_key(header::UPGRADE)
}

/// Drops the hop-by-hop headers, and those `Connection` names.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| HeaderName::from_bytes(t.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
    headers.remove(header::TRANSFER_ENCODING);
}

/// The request's cookies without the login's.
fn strip_login_cookie(headers: &mut HeaderMap) {
    let kept: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .filter(|pair| pair.split_once('=').map_or(*pair, |(n, _)| n).trim() != COOKIE)
        .map(str::to_owned)
        .collect();
    headers.remove(header::COOKIE);
    if !kept.is_empty()
        && let Ok(value) = HeaderValue::from_str(&kept.join("; "))
    {
        headers.insert(header::COOKIE, value);
    }
}

/// Whether a `Set-Cookie` sets the login cookie, whose name browsers match without case for its prefix.
fn sets_login_cookie(value: &HeaderValue) -> bool {
    let value = String::from_utf8_lossy(value.as_bytes());
    let name = value.split(';').next().unwrap_or_default();
    let name = name.split_once('=').map_or(name, |(n, _)| n).trim();
    name.eq_ignore_ascii_case(COOKIE)
}

/// What a response from the pod becomes: without hop-by-hop headers (but for a `101`'s), without anything setting the
/// login cookie or clearing site data, uncacheable, and with the preview policy.
pub fn answer(mut response: Response, ui_origin: &str) -> Response {
    let switching = response.status() == StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    if !switching {
        strip_hop_by_hop(headers);
    }
    let cookies: Vec<HeaderValue> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter(|v| !sets_login_cookie(v))
        .cloned()
        .collect();
    headers.remove(header::SET_COOKIE);
    for cookie in cookies {
        headers.append(header::SET_COOKIE, cookie);
    }
    // Never kept by a cache: a copy would be served without the login's check, even after the login has ended.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.remove(header::EXPIRES);
    headers.remove(header::PRAGMA);
    // Clearing cookies reaches the whole registrable domain, the UI's gateway cookies with it.
    headers.remove("clear-site-data");
    no_reports(headers);
    if let Ok(policy) = HeaderValue::from_str(&policy(ui_origin)) {
        headers.append(header::CONTENT_SECURITY_POLICY, policy);
    }
    response
}

/// Headers that name where a browser sends reports, which it does outside the policy's `connect-src`.
const REPORTING: [&str; 4] = [
    "reporting-endpoints",
    "report-to",
    "nel",
    "content-security-policy-report-only",
];

/// Takes away the app's ways to have the browser send reports: the headers that name endpoints, a report-only policy
/// (which only reports), and the `report-uri` and `report-to` directives of its policies. Otherwise a violation report
/// would carry what the page knows to wherever the app says, past `connect-src 'self'`.
fn no_reports(headers: &mut HeaderMap) {
    for name in REPORTING {
        headers.remove(name);
    }
    let reports = |directive: &&str| {
        let name = directive
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default();
        name.eq_ignore_ascii_case("report-uri") || name.eq_ignore_ascii_case("report-to")
    };
    let policies: Vec<HeaderValue> = headers
        .get_all(header::CONTENT_SECURITY_POLICY)
        .iter()
        .filter_map(|value| {
            let value = String::from_utf8_lossy(value.as_bytes());
            let kept: Vec<String> = value
                .split(',')
                .map(|policy| {
                    policy
                        .split(';')
                        .map(str::trim)
                        .filter(|d| !d.is_empty() && !reports(d))
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .filter(|policy| !policy.is_empty())
                .collect();
            HeaderValue::from_str(&kept.join(", "))
                .ok()
                .filter(|v| !v.is_empty())
        })
        .collect();
    headers.remove(header::CONTENT_SECURITY_POLICY);
    for policy in policies {
        headers.append(header::CONTENT_SECURITY_POLICY, policy);
    }
}

/// A request as it goes to the pod: to `localhost:<port>`, saying where it was made to, without the login.
fn outgoing(
    method: Method,
    uri: &axum::http::Uri,
    mut headers: HeaderMap,
    body: Body,
    port: u16,
    host: &str,
    upgrade: bool,
) -> Request {
    let upgrade_to = headers.get(header::UPGRADE).cloned();
    strip_hop_by_hop(&mut headers);
    strip_login_cookie(&mut headers);
    if upgrade && let Some(to) = upgrade_to {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, to);
    }
    headers.insert(
        header::HOST,
        HeaderValue::from_str(&format!("localhost:{port}")).expect("an ASCII host"),
    );
    if let Ok(host) = HeaderValue::from_str(host) {
        headers.insert("x-forwarded-host", host);
    }
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    let mut request = Request::new(body);
    *request.method_mut() = method;
    *request.uri_mut() = path.parse().unwrap_or_else(|_| "/".parse().expect("a URI"));
    *request.version_mut() = Version::HTTP_11;
    *request.headers_mut() = headers;
    request
}

async fn connect(
    previews: &Previews,
    session: Uuid,
    port: u16,
) -> Result<SendRequest<Body>, Unreachable> {
    let io = previews.0.pods.open(session, port).await?;
    let (sender, connection) = http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| Unreachable::Other(format!("talking to the port: {e}")))?;
    tokio::spawn(async move {
        if let Err(e) = connection.with_upgrades().await {
            tracing::debug!(%session, port, error = %e, "a preview connection ended");
        }
    });
    Ok(sender)
}

/// Passes `request` to `port` in the login's session, and its answer back.
pub async fn forward(
    previews: &Previews,
    login: &Login,
    port: u16,
    host: &str,
    mut request: Request,
) -> Result<Response, Unreachable> {
    let session = login.session_id;
    let key = (session, port);
    let upgrade = is_upgrade(request.headers());
    let downstream = upgrade.then(|| hyper::upgrade::on(&mut request));
    let (parts, body) = request.into_parts();
    let pooled = if upgrade {
        None
    } else {
        previews.0.pool.take(key)
    };
    let was_pooled = pooled.is_some();
    let mut sender = match pooled {
        Some(sender) => sender,
        None => connect(previews, session, port).await?,
    };
    let first = outgoing(
        parts.method,
        &parts.uri,
        parts.headers,
        body,
        port,
        host,
        upgrade,
    );
    // A pooled connection may have closed meanwhile: a request hyper hands back unsent goes again on a new one, its
    // body untouched. One that was sent, even in part, isn't sent twice.
    let mut response = match sender.try_send_request(first).await {
        Ok(response) => response,
        Err(mut e) => {
            let unsent = e.take_message().filter(|_| was_pooled);
            let error = e.into_error();
            let Some(unsent) = unsent else {
                return Err(Unreachable::Other(format!("the port's answer: {error}")));
            };
            tracing::debug!(%session, port, %error, "a pooled preview connection had closed");
            sender = connect(previews, session, port).await?;
            sender
                .send_request(unsent)
                .await
                .map_err(|e| Unreachable::Other(format!("the port's answer: {e}")))?
        }
    };
    if let Some(downstream) = downstream
        && response.status() == StatusCode::SWITCHING_PROTOCOLS
    {
        let upstream = hyper::upgrade::on(&mut response);
        let previews = previews.clone();
        let login = login.clone();
        tokio::spawn(async move {
            let (Ok(down), Ok(up)) = (downstream.await, upstream.await) else {
                return;
            };
            let (mut down, mut up) = (TokioIo::new(down), TokioIo::new(up));
            // Only as long as the login that opened it: its expiry, or its ending, closes it.
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut down, &mut up) => {}
                () = super::until_ended(&previews, &login) => {
                    tracing::debug!(session = %login.session_id, "a preview WebSocket's login ended");
                }
            }
        });
    } else if !upgrade {
        let previews = previews.clone();
        tokio::spawn(async move {
            // Ready again once this answer's body has been read through.
            if sender.ready().await.is_ok() {
                previews.0.pool.put(key, sender);
            }
        });
    }
    Ok(answer(response.map(Body::new), &login.ui_origin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_cookie_is_stripped_and_others_kept() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; __Host-sloppod-preview=secret"),
        );
        headers.append(header::COOKIE, HeaderValue::from_static("b=2"));
        strip_login_cookie(&mut headers);
        assert_eq!(headers.get(header::COOKIE).unwrap(), "a=1; b=2");

        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("__Host-sloppod-preview=secret"),
        );
        strip_login_cookie(&mut headers);
        assert!(headers.get(header::COOKIE).is_none());
    }

    #[test]
    fn hop_by_hop_headers_and_those_connection_names_go() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, x-private"),
        );
        headers.insert("x-private", HeaderValue::from_static("1"));
        headers.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        headers.insert("x-kept", HeaderValue::from_static("1"));
        strip_hop_by_hop(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key("x-kept"));
    }
}
