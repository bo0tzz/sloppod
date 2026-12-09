//! The runtime's own fetches of URLs a user gives it, e.g. an image link pasted as a prompt (#282). The runtime's
//! egress has no network policy (ADR 11), so the guard is here, in code: http(s) only, no proxy, only public addresses
//! (by the resolver for names, and checked by hand for a URL that names an address), every redirect's target checked
//! the same way, and the answer limited in time and size.

use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::Duration;

use axum::http::{StatusCode, header};
use futures::StreamExt;

use crate::proxy::{Resolver, host_ip};

/// How many redirects one fetch follows.
const REDIRECTS: usize = 3;
/// The largest image fetched; it's scaled down after, so this only bounds what the runtime holds.
pub const MAX_IMAGE_BYTES: usize = 20 << 20;
const TIMEOUT: Duration = Duration::from_secs(15);

/// Why a fetch gave nothing, in words for the user.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum FetchError {
    /// The URL or a redirect's target is somewhere the runtime won't fetch from.
    #[error("{0}")]
    Refused(String),
    /// What's there isn't an image.
    #[error("{0}")]
    NotImage(String),
    #[error("{0}")]
    Failed(String),
}

/// The client for fetches of what users give the runtime: public addresses only.
pub static PUBLIC: LazyLock<Guarded> = LazyLock::new(Guarded::default);

pub struct Image {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// A client that only reaches what `allowed` lets through.
pub struct Guarded {
    http: reqwest::Client,
    allowed: fn(IpAddr) -> bool,
    /// For the whole fetch: every redirect and the body.
    deadline: Duration,
}

impl Default for Guarded {
    /// Public addresses only.
    fn default() -> Self {
        Self::new(is_public, TIMEOUT)
    }
}

impl Guarded {
    fn new(allowed: fn(IpAddr) -> bool, deadline: Duration) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // Each redirect is followed by hand, so its target is checked first.
            .redirect(reqwest::redirect::Policy::none())
            // Through a proxy, the address checked wouldn't be the one the request goes to.
            .no_proxy()
            .dns_resolver(Resolver {
                allowed,
                refusal: "isn't a public address",
            })
            .build()
            .expect("building the guarded client");
        Self {
            http,
            allowed,
            deadline,
        }
    }

    /// Why `url` can't be fetched, if it can't, before any request: its scheme, credentials in it, or the address it
    /// names. A name is checked as it resolves, on every connection.
    fn check(&self, url: &reqwest::Url) -> Result<(), FetchError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(FetchError::Refused(
                "only http and https links are fetched".into(),
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(FetchError::Refused(
                "a link with credentials in it isn't fetched".into(),
            ));
        }
        match host_ip(url.as_str()) {
            Some(Ok(ip)) if (self.allowed)(ip) => Ok(()),
            Some(Ok(ip)) => Err(FetchError::Refused(format!("{ip} isn't a public address"))),
            Some(Err(_)) => Ok(()),
            None => Err(FetchError::Refused("the link has no host".into())),
        }
    }

    /// The image at `url`, following a few redirects; anything but an `image/*` answer within the size limit is
    /// an error.
    pub async fn image(&self, url: &str) -> Result<Image, FetchError> {
        tokio::time::timeout(self.deadline, self.follow(url))
            .await
            .map_err(|_| FetchError::Failed("the server took too long".into()))?
    }

    async fn follow(&self, url: &str) -> Result<Image, FetchError> {
        let mut url = reqwest::Url::parse(url)
            .map_err(|_| FetchError::Refused("that isn't a link".into()))?;
        for _ in 0..=REDIRECTS {
            self.check(&url)?;
            let response = self
                .http
                .get(url.clone())
                .header(header::ACCEPT, "image/*")
                .send()
                .await
                .map_err(|e| FetchError::Failed(reason(&e)))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .ok_or_else(|| FetchError::Failed(format!("{status} without a Location")))?;
                url = url
                    .join(location)
                    .map_err(|_| FetchError::Failed(format!("redirected to {location}")))?;
                continue;
            }
            return read_image(response).await;
        }
        Err(FetchError::Refused(format!(
            "more than {REDIRECTS} redirects"
        )))
    }
}

async fn read_image(response: reqwest::Response) -> Result<Image, FetchError> {
    let status = response.status();
    if status != StatusCode::OK {
        return Err(FetchError::Failed(format!("the server answered {status}")));
    }
    let mime_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|t| t.to_str().ok())
        .and_then(|t| t.split(';').next())
        .map(|t| t.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !mime_type.starts_with("image/") {
        return Err(FetchError::NotImage(format!(
            "it's {}, not an image",
            if mime_type.is_empty() {
                "of no stated type"
            } else {
                &mime_type
            }
        )));
    }
    let too_big = || FetchError::Failed(format!("the image is over {} MB", MAX_IMAGE_BYTES >> 20));
    if response
        .content_length()
        .is_some_and(|length| length > MAX_IMAGE_BYTES as u64)
    {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| FetchError::Failed(reason(&e)))?;
        if bytes.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(too_big());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Image { mime_type, bytes })
}

/// The innermost cause of a failed request, which says what went wrong (e.g. the resolver's refusal), rather than
/// reqwest's "error sending request".
fn reason(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "the server took too long".into();
    }
    let mut source: &dyn std::error::Error = e;
    while let Some(inner) = source.source() {
        source = inner;
    }
    source.to_string()
}

/// Whether `ip` is an address on the public internet: not loopback, private, link-local, shared, reserved or
/// otherwise special-purpose. A public name can resolve to any address, so a link is refused where it points inward.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            // NAT64's well-known prefix carries an IPv4 address in its last 32 bits.
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [.., hi, lo] = s;
                return is_public(IpAddr::V4(std::net::Ipv4Addr::from(
                    (u32::from(hi) << 16) | u32::from(lo),
                )));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] == 0x2001 && s[1] == 0x0db8))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::get;

    /// A server on loopback: `/image` is a PNG, `/page` HTML, `/big` an image over the limit, `/to?url=` redirects
    /// there, `/loop` redirects to itself, and `/slow` and `/slower` take 300 ms to redirect to `/image` and to `/slow`.
    /// It counts what reaches it.
    async fn server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let app = axum::Router::new()
            .route(
                "/image",
                get(|| async { ([(header::CONTENT_TYPE, "image/png")], b"\x89PNG".to_vec()) }),
            )
            .route(
                "/page",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], "<html></html>") }),
            )
            .route(
                "/big",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "image/png")],
                        vec![0u8; MAX_IMAGE_BYTES + 1],
                    )
                }),
            )
            .route(
                "/to",
                get(
                    |axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move { Redirect::to(&q["url"]).into_response() },
                ),
            )
            .route("/loop", get(|| async { Redirect::to("/loop") }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Redirect::to("/image")
                }),
            )
            .route(
                "/slower",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Redirect::to("/slow")
                }),
            )
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    next.run(request)
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, hits)
    }

    /// Public addresses and the test server's.
    fn with_test_server() -> Guarded {
        Guarded::new(
            |ip| ip == IpAddr::from([127, 0, 0, 1]) || is_public(ip),
            TIMEOUT,
        )
    }

    fn refused(result: Result<Image, FetchError>) -> bool {
        matches!(result, Err(FetchError::Refused(_)))
    }

    #[tokio::test]
    async fn fetches_an_image() {
        let (base, _) = server().await;
        let image = with_test_server()
            .image(&format!("{base}/to?url=/image"))
            .await
            .unwrap();
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(image.bytes, b"\x89PNG");
    }

    #[tokio::test]
    async fn only_an_image_within_the_limit() {
        let (base, _) = server().await;
        let guarded = with_test_server();
        assert!(matches!(
            guarded.image(&format!("{base}/page")).await,
            Err(FetchError::NotImage(_))
        ));
        assert!(matches!(
            guarded.image(&format!("{base}/big")).await,
            Err(FetchError::Failed(_))
        ));
        assert!(refused(guarded.image(&format!("{base}/loop")).await));
    }

    #[tokio::test]
    async fn the_deadline_is_for_the_whole_fetch() {
        let (base, _) = server().await;
        let guarded = Guarded::new(
            |ip| ip == IpAddr::from([127, 0, 0, 1]),
            Duration::from_millis(500),
        );
        assert!(guarded.image(&format!("{base}/slow")).await.is_ok());
        // Each redirect within it, but not both.
        assert_eq!(
            guarded.image(&format!("{base}/slower")).await.err(),
            Some(FetchError::Failed("the server took too long".into()))
        );
    }

    #[tokio::test]
    async fn refuses_addresses_that_arent_public() {
        let (base, hits) = server().await;
        let port = base.rsplit(':').next().unwrap();
        let guarded = Guarded::default();
        for url in [
            format!("{base}/image"),
            format!("http://[::1]:{port}/image"),
            format!("http://[::ffff:127.0.0.1]:{port}/image"),
            format!("http://2130706433:{port}/image"),
            format!("http://0x7f.1:{port}/image"),
            "http://10.0.0.1/".into(),
            "http://172.16.0.1/".into(),
            "http://192.168.1.1/".into(),
            "http://100.64.0.1/".into(),
            "http://169.254.169.254/latest/meta-data/".into(),
            "http://[fd00::1]/".into(),
            "http://[fe80::1]/".into(),
            "http://0.0.0.0/".into(),
            "file:///etc/passwd".into(),
            "ftp://example.com/a.png".into(),
            "http://user:pass@example.com/a.png".into(),
        ] {
            assert!(refused(guarded.image(&url).await), "{url}");
        }
        // A name is refused by the resolver, when it would connect.
        let named = guarded
            .image(&format!("http://localhost:{port}/image"))
            .await;
        assert!(
            matches!(&named, Err(FetchError::Failed(reason)) if reason.contains("isn't a public address")),
            "{:?}",
            named.err()
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn refuses_a_redirect_to_an_address_that_isnt_public() {
        let (base, hits) = server().await;
        let port = base.rsplit(':').next().unwrap();
        let guarded = with_test_server();
        for target in [
            format!("http://127.0.0.2:{port}/image"),
            format!("http://[::1]:{port}/image"),
            "http://169.254.169.254/latest/meta-data/".into(),
            "http://10.96.0.1/".into(),
            "file:///etc/passwd".into(),
        ] {
            let url = format!(
                "{base}/to?url={}",
                percent_encoding::utf8_percent_encode(&target, percent_encoding::NON_ALPHANUMERIC)
            );
            assert!(refused(guarded.image(&url).await), "{target}");
        }
        // Only the redirects themselves reached the server.
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    #[test]
    fn tells_public_addresses_apart() {
        for ip in [
            "93.184.215.14",
            "2606:2800:21f:cb07:6820:80da:af6b:8b2c",
            "64:ff9b::808:808",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "240.0.0.1",
            "198.18.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
