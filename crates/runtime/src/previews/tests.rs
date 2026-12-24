use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::*;

const DOMAIN: &str = "preview.test";
const UI: &str = "https://sloppod.test";

/// Stands in for session pods: every stream reaches the test's server, as a port in the pod would.
struct FakePods {
    server: SocketAddr,
    opens: AtomicUsize,
    woken: Mutex<Vec<Uuid>>,
}

#[async_trait]
impl Pods for FakePods {
    async fn open(&self, _session: Uuid, _port: u16) -> Result<Io, Unreachable> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let stream = tokio::net::TcpStream::connect(self.server)
            .await
            .map_err(|e| Unreachable::NotListening(e.to_string()))?;
        Ok(Box::new(stream))
    }

    async fn wake(&self, login: &Login) -> Result<(), String> {
        self.woken.lock().unwrap().push(login.session_id);
        Ok(())
    }
}

/// Stands in for the session's workspace, for the files host: a file read from it, or one that isn't there.
#[derive(Default)]
struct FakeFiles {
    files: Mutex<HashMap<String, Vec<u8>>>,
    reads: AtomicUsize,
}

#[async_trait]
impl crate::shown::Pods for FakeFiles {
    async fn read(
        &self,
        _session: Uuid,
        path: &str,
        _unless: Option<sloppod_protocol::link::FileStamp>,
    ) -> Result<crate::shown::Live, crate::shown::Unread> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let Some(bytes) = self.lock().get(path).cloned() else {
            return Err(crate::shown::Unread::Failed(format!(
                "{path} doesn't exist"
            )));
        };
        let stamp = sloppod_protocol::link::FileStamp {
            size: bytes.len() as u64,
            mtime: 1,
        };
        Ok(crate::shown::Live::Changed {
            stamp,
            bytes: futures::stream::once(async move { Ok(bytes::Bytes::from(bytes)) }).boxed(),
        })
    }

    async fn listens(&self, _session: Uuid, _port: u16) -> Result<(), String> {
        Ok(())
    }
}
/// What the session serves: an echo of what reached it, a WebSocket echo, and a script.
async fn app_server() -> SocketAddr {
    async fn echo(headers: HeaderMap) -> Response {
        let get = |name: &str| {
            headers
                .get(name)
                .map(|v| v.to_str().unwrap().to_owned())
                .unwrap_or_default()
        };
        let body = json!({
            "host": get("host"),
            "forwarded_host": get("x-forwarded-host"),
            "forwarded_proto": get("x-forwarded-proto"),
            "cookie": get("cookie"),
        });
        let mut response = Json(body).into_response();
        let headers = response.headers_mut();
        headers.append(
            header::SET_COOKIE,
            HeaderValue::from_static("__host-sloppod-preview=planted; Path=/"),
        );
        headers.append(
            header::SET_COOKIE,
            HeaderValue::from_static("app=1; Path=/"),
        );
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "img-src 'none'; report-uri https://exfil.test/csp; report-to leak, script-src 'self'; Report-To leak",
            ),
        );
        // Places for the browser to send reports to, past `connect-src`: none may reach it.
        for (name, value) in [
            (
                "content-security-policy-report-only",
                "default-src 'none'; report-uri https://exfil.test/ro",
            ),
            ("reporting-endpoints", "leak=\"https://exfil.test/r\""),
            (
                "report-to",
                "{\"group\":\"leak\",\"max_age\":86400,\"endpoints\":[{\"url\":\"https://exfil.test/r\"}]}",
            ),
            ("nel", "{\"report_to\":\"leak\",\"max_age\":86400}"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        // Cacheable by anyone, and clearing the site's cookies: neither may reach the browser.
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        );
        headers.insert(
            header::EXPIRES,
            HeaderValue::from_static("Wed, 21 Oct 2099 07:28:00 GMT"),
        );
        headers.insert("clear-site-data", HeaderValue::from_static("\"cookies\""));
        response
    }
    async fn ws(upgrade: WebSocketUpgrade) -> Response {
        upgrade.on_upgrade(|mut socket| async move {
            while let Some(Ok(message)) = socket.next().await {
                if let Message::Text(text) = message {
                    let _ = socket
                        .send(Message::Text(format!("echo {text}").into()))
                        .await;
                }
            }
        })
    }
    let app = Router::new()
        .route("/echo", get(echo))
        .route("/ws", get(ws))
        .route("/sw.js", get(|| async { "self.onfetch = () => {}" }))
        .route(
            "/upload",
            axum::routing::post(|body: String| async move { format!("got {body}") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    addr
}

/// How many of these tests run at once. Each holds a connection while what it tests takes another, and sqlx's test
/// pools share 20 connections between them: all of them at once wait on each other until a connection times out.
static AT_ONCE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

struct Setup {
    _turn: tokio::sync::SemaphorePermit<'static>,
    pool: PgPool,
    pods: Arc<FakePods>,
    files: Arc<FakeFiles>,
    shown: crate::shown::Shown,
    blobs: Arc<sloppod_contracts::blob::Memory>,
    previews: Previews,
    addr: SocketAddr,
    session: Uuid,
}

/// A stand-in for the viewers' build: its page and one script.
fn viewers() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("sloppod-viewers-{}", Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), VIEWER_PAGE).unwrap();
    std::fs::write(dir.join("assets/index-abc.js"), "run()").unwrap();
    dir
}

const VIEWER_PAGE: &str = "<script type=module src=/_sloppod/viewers/assets/index-abc.js></script>";

async fn setup(pool: PgPool) -> Setup {
    let turn = AT_ONCE.acquire().await.unwrap();
    let session = sloppod_db::test_util::session(&pool, "dev").await;
    db::set_phase(&pool, session, Phase::Idle).await.unwrap();
    let pods = Arc::new(FakePods {
        server: app_server().await,
        opens: AtomicUsize::new(0),
        woken: Mutex::default(),
    });
    let files = Arc::new(FakeFiles::default());
    let blobs = Arc::new(sloppod_contracts::blob::Memory::default());
    let shown = crate::shown::Shown::new(pool.clone(), blobs.clone(), files.clone());
    let previews = Previews::new(
        DOMAIN.into(),
        pool.clone(),
        pods.clone(),
        shown.clone(),
        blobs.clone(),
    )
    .with_viewers(viewers())
    .rechecking(Duration::from_millis(100));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = previews.clone().router();
    tokio::spawn(async move { axum::serve(listener, app).await });
    Setup {
        _turn: turn,
        pool,
        pods,
        files,
        blobs,
        shown,
        previews,
        addr,
        session,
    }
}

impl Setup {
    fn host(&self, port: u16) -> String {
        host_for(DOMAIN, self.session, port)
    }

    /// A client that reaches the preview server for `host`, following no redirects.
    fn client(&self, host: &str) -> reqwest::Client {
        reqwest::Client::builder()
            .resolve(host, self.addr)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.addr.port())
    }

    async fn mint(&self, owner: &str, host: &str, path: &str) -> String {
        mint_token(
            &self.pool,
            Mint {
                owner,
                session: self.session,
                host,
                path,
                ui_origin: UI,
            },
        )
        .await
        .unwrap()
    }

    async fn auth(&self, host: &str, token: &str) -> reqwest::Response {
        self.client(host)
            .get(self.url(host, &format!("{AUTH}?token={token}")))
            .send()
            .await
            .unwrap()
    }

    /// Logs in on `host`, giving the cookie as a request sends it back.
    async fn login(&self, host: &str) -> String {
        let token = self.mint("dev", host, "/echo?x=1").await;
        let response = self.auth(host, &token).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/echo?x=1");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        let set = response.headers()[header::SET_COOKIE].to_str().unwrap();
        for part in [
            "Path=/",
            "Max-Age=43200",
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
        ] {
            assert!(set.contains(part), "{set}");
        }
        assert!(!set.to_ascii_lowercase().contains("domain="), "{set}");
        set.split(';').next().unwrap().to_owned()
    }

    async fn get(&self, host: &str, path: &str, cookie: &str) -> reqwest::Response {
        self.client(host)
            .get(self.url(host, path))
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap()
    }
}

#[test]
fn a_host_names_a_session_prefix_and_a_port() {
    let session: Uuid = "705ea9ba-665f-4c1e-9f3b-0123456789ab".parse().unwrap();
    let host = host_for("preview.sloppod.example", session, 5173);
    assert_eq!(host, "705ea9ba665f-5173.preview.sloppod.example");
    let named = Named {
        prefix: "705ea9ba665f".into(),
        target: Target::Port(5173),
    };
    assert_eq!(
        parse_host("preview.sloppod.example", &host),
        Some(named.clone())
    );
    assert_eq!(
        parse_host(
            "preview.sloppod.example",
            "705EA9BA665F-5173.Preview.Sloppod.Example:443"
        ),
        Some(named)
    );
    for bad in [
        "preview.sloppod.example",
        "705ea9ba665f-5173.preview.sloppod.example.evil",
        "705ea9ba665f-5173.evilpreview.sloppod.example",
        "x.705ea9ba665f-5173.preview.sloppod.example",
        "705ea9ba665-5173.preview.sloppod.example",
        "705ea9ba665g-5173.preview.sloppod.example",
        "705ea9ba665f-0.preview.sloppod.example",
        "705ea9ba665f-05173.preview.sloppod.example",
        "705ea9ba665f-70000.preview.sloppod.example",
        "705ea9ba665f-filez.preview.sloppod.example",
        "705ea9ba665f-files-1.preview.sloppod.example",
        "sloppod.example",
    ] {
        assert_eq!(parse_host("preview.sloppod.example", bad), None, "{bad}");
    }
    assert_eq!(
        parse_host(
            "preview.sloppod.example",
            &files_host("preview.sloppod.example", session)
        ),
        Some(Named {
            prefix: "705ea9ba665f".into(),
            target: Target::Files,
        })
    );
}

#[test]
fn a_login_lands_only_on_its_own_host() {
    assert_eq!(landing("/"), Some("/".into()));
    assert_eq!(landing("/a/b?c=d#e"), Some("/a/b?c=d#e".into()));
    for bad in [
        "",
        "a",
        "//evil.example",
        "/\\evil.example",
        "/a b",
        "/a\nb",
    ] {
        assert_eq!(landing(bad), None, "{bad:?}");
    }
}

#[test]
fn only_same_origin_requests_get_through_but_navigations_that_read() {
    let headers = |pairs: &[(&'static str, &'static str)]| {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    };
    let host = "705ea9ba665f-5173.preview.test";
    let get = |pairs| cross_origin(&Method::GET, &headers(pairs), host);
    let post = |pairs| cross_origin(&Method::POST, &headers(pairs), host);
    assert!(!get(&[]));
    assert!(!post(&[]));
    assert!(!get(&[
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "cors")
    ]));
    assert!(!get(&[
        ("sec-fetch-site", "same-site"),
        ("sec-fetch-mode", "navigate")
    ]));
    assert!(get(&[
        ("sec-fetch-site", "same-site"),
        ("sec-fetch-mode", "no-cors")
    ]));
    assert!(get(&[
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-mode", "websocket")
    ]));
    // A form another origin posts here is a navigation, but a write: refused.
    assert!(post(&[
        ("sec-fetch-site", "same-site"),
        ("sec-fetch-mode", "navigate")
    ]));
    assert!(!post(&[
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("origin", "https://705ea9ba665f-5173.preview.test"),
    ]));
    // Without Sec-Fetch-*, a write's Origin decides.
    assert!(post(&[(
        "origin",
        "https://705ea9ba665f-5174.preview.test"
    )]));
    assert!(!post(&[(
        "origin",
        "https://705ea9ba665f-5173.preview.test"
    )]));
    assert!(!get(&[("origin", "https://elsewhere.test")]));
    // A WebSocket handshake writes: a sibling's is refused by its Origin even without Sec-Fetch-*.
    let upgrade = |origin: &'static str| {
        cross_origin(
            &Method::GET,
            &headers(&[
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("origin", origin),
            ]),
            host,
        )
    };
    assert!(upgrade("https://705ea9ba665f-5174.preview.test"));
    assert!(!upgrade("https://705ea9ba665f-5173.preview.test"));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_token_logs_in_once_and_only_on_its_host_in_time(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);

    // Once.
    let cookie = s.login(&host).await;
    assert!(cookie.starts_with("__Host-sloppod-preview="));
    let token = s.mint("dev", &host, "/").await;
    assert_eq!(s.auth(&host, &token).await.status(), StatusCode::SEE_OTHER);
    let again = s.auth(&host, &token).await;
    assert_eq!(again.status(), StatusCode::FORBIDDEN);
    assert!(again.headers().get(header::SET_COOKIE).is_none());

    // Not on another port's host, which uses it up.
    let token = s.mint("dev", &host, "/").await;
    assert_eq!(
        s.auth(&s.host(5174), &token).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(s.auth(&host, &token).await.status(), StatusCode::FORBIDDEN);

    // Not once expired.
    let token = s.mint("dev", &host, "/").await;
    sqlx::query("update preview_tokens set expires_at = now() - interval '1 second'")
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(s.auth(&host, &token).await.status(), StatusCode::FORBIDDEN);

    // Not for someone who doesn't own the session.
    let token = s.mint("mallory", &host, "/").await;
    assert_eq!(s.auth(&host, &token).await.status(), StatusCode::FORBIDDEN);

    // Nor a made-up one.
    assert_eq!(
        s.auth(&host, "nonsense").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(s.auth(&host, "").await.status(), StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_login_opens_only_its_own_host_while_its_owner_has_the_session(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::OK
    );

    // Another port's host, or another session's.
    let other_port = s.host(5174);
    let refused = s.get(&other_port, "/echo", &cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(
        refused
            .text()
            .await
            .unwrap()
            .contains("Open this preview from sloppod")
    );
    let other = sloppod_db::test_util::session(&s.pool, "dev").await;
    let other_host = host_for(DOMAIN, other, 5173);
    assert_eq!(
        s.get(&other_host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );
    // No cookie at all.
    assert_eq!(
        s.get(&host, "/echo", "").await.status(),
        StatusCode::FORBIDDEN
    );

    // Once the session changes hands, the login opens nothing.
    sqlx::query("update sessions set owner = 'mallory' where id = $1")
        .bind(s.session)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("update sessions set owner = 'dev' where id = $1")
        .bind(s.session)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::OK
    );

    // Ending the user's logins, from Settings.
    end_all(&s.pool, "dev").await.unwrap();
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );

    // Deleting the session ends them too, and an expired one opens nothing.
    let cookie = s.login(&host).await;
    db::mark_deleted(&s.pool, s.session).await.unwrap();
    let left: i64 = sqlx::query_scalar("select count(*) from preview_logins")
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_expired_login_opens_nothing(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    sqlx::query("update preview_logins set expires_at = now() - interval '1 second'")
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn requests_reach_the_port_without_the_login_and_answers_carry_the_policy(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    let response = s
        .get(&host, "/echo", &format!("theme=dark; {cookie}; app=1"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    // The login cookie doesn't come back set by the app, and the app's own cookies do.
    let set: Vec<_> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(set, ["app=1; Path=/"]);
    // Both policies: the preview's, framed only by the UI, and the app's own, which can only narrow it.
    let policies: Vec<_> = response
        .headers()
        .get_all(header::CONTENT_SECURITY_POLICY)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect();
    assert!(
        policies.contains(&"img-src 'none', script-src 'self'".to_owned()),
        "{policies:?}"
    );
    let ours = policies
        .iter()
        .find(|p| p.contains("default-src"))
        .expect("the preview policy");
    for part in [
        "default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'",
        "connect-src 'self'",
        "form-action 'self'",
        "base-uri 'self'",
        "webrtc 'block'",
        "frame-ancestors https://sloppod.test",
    ] {
        assert!(ours.contains(part), "{ours}");
    }

    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(response.headers().get(header::EXPIRES).is_none());
    assert!(response.headers().get("clear-site-data").is_none());
    for name in [
        "content-security-policy-report-only",
        "reporting-endpoints",
        "report-to",
        "nel",
    ] {
        assert!(response.headers().get(name).is_none(), "{name}");
    }
    assert!(
        !policies
            .iter()
            .any(|p| p.contains("exfil") || p.to_ascii_lowercase().contains("report")),
        "{policies:?}"
    );
    let seen: Value = response.json().await.unwrap();
    assert_eq!(seen["host"], "localhost:5173");
    assert_eq!(seen["forwarded_host"], host.as_str());
    assert_eq!(seen["forwarded_proto"], "https");
    assert_eq!(seen["cookie"], "theme=dark; app=1");

    // The stream is kept for the next request.
    for _ in 0..50 {
        if s.previews.0.pool.idle(s.session, 5173) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(s.previews.0.pool.idle(s.session, 5173), 1);
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::OK
    );
    assert_eq!(s.pods.opens.load(Ordering::SeqCst), 1);

    // The user's use of it is the session's activity.
    let active: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select active_at from sessions where id = $1")
            .bind(s.session)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert!(chrono::Utc::now() - active < chrono::Duration::seconds(30));

    // A body goes through as it came.
    let upload = s
        .client(&host)
        .post(s.url(&host, "/upload"))
        .header(header::COOKIE, &cookie)
        .body("a payload")
        .send()
        .await
        .unwrap();
    assert_eq!(upload.text().await.unwrap(), "got a payload");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_websocket_is_carried_both_ways(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    let mut request = format!("ws://{host}/ws").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let (mut socket, response) = tokio_tungstenite::client_async(request, tcp).await.unwrap();
    assert!(
        response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .is_some()
    );
    for word in ["hello", "again"] {
        socket
            .send(tungstenite::Message::Text(word.into()))
            .await
            .unwrap();
        let Some(Ok(tungstenite::Message::Text(answer))) = socket.next().await else {
            panic!("no answer");
        };
        assert_eq!(answer.as_str(), format!("echo {word}"));
    }

    // Ending the user's logins closes the WebSocket their login opened, without either end closing it.
    end_all(&s.pool, "dev").await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                None | Some(Err(_)) | Some(Ok(tungstenite::Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the WebSocket outlived its login");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn no_service_worker_is_registered_and_the_runtime_s_paths_are_its_own(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    let script = s
        .client(&host)
        .get(s.url(&host, "/sw.js"))
        .header(header::COOKIE, &cookie)
        .header("service-worker", "script")
        .send()
        .await
        .unwrap();
    assert_eq!(script.status(), StatusCode::FORBIDDEN);
    // The same script as a plain fetch, or a worker's, is the app's.
    assert_eq!(
        s.get(&host, "/sw.js", &cookie).await.status(),
        StatusCode::OK
    );

    assert_eq!(
        s.get(&host, "/_sloppod/anything", &cookie).await.status(),
        StatusCode::NOT_FOUND
    );
    // A host that isn't a preview host is refused before anything else.
    let elsewhere = "sloppod.test";
    assert_eq!(
        s.get(elsewhere, "/echo", &cookie).await.status(),
        StatusCode::NOT_FOUND
    );
    // And a sibling preview host's page can't make requests here.
    let sibling = s
        .client(&host)
        .get(s.url(&host, "/echo"))
        .header(header::COOKIE, &cookie)
        .header("sec-fetch-site", "same-site")
        .header("sec-fetch-mode", "cors")
        .send()
        .await
        .unwrap();
    assert_eq!(sibling.status(), StatusCode::FORBIDDEN);
    // Nor post a form here: a navigation, but a write, which the login's SameSite=Lax cookie would go with.
    let form = s
        .client(&host)
        .post(s.url(&host, "/upload"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, format!("https://{}", s.host(5174)))
        .header("sec-fetch-site", "same-site")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-user", "?1")
        .body("a payload")
        .send()
        .await
        .unwrap();
    assert_eq!(form.status(), StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_parked_session_s_port_gets_a_page_with_a_wake_button_not_a_wake(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    db::set_phase(&s.pool, s.session, Phase::Parked)
        .await
        .unwrap();
    let page = s.get(&host, "/app?x=\"1\"", &cookie).await;
    assert_eq!(page.status(), StatusCode::SERVICE_UNAVAILABLE);
    let policy = page.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(policy.contains("default-src 'none'"), "{policy}");
    assert!(
        policy.contains("frame-ancestors https://sloppod.test"),
        "{policy}"
    );
    let html = page.text().await.unwrap();
    assert!(html.contains("The session is parked"), "{html}");
    assert!(html.contains("action=\"/_sloppod/wake\""), "{html}");
    assert!(!html.contains("<script"), "{html}");
    assert_eq!(s.pods.opens.load(Ordering::SeqCst), 0);
    assert!(s.pods.woken.lock().unwrap().is_empty());

    // The form wakes it only when the user presses it on the host's own page: not from another origin, nor from a
    // script of the app's own, which can post with the same Origin and cookie but not as a user-activated navigation.
    let wake = |origin: String, mode: &'static str, user: bool| {
        let request = s
            .client(&host)
            .post(s.url(&host, WAKE))
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, origin)
            .header("sec-fetch-site", "same-origin")
            .header("sec-fetch-mode", mode)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body("path=%2Fapp%3Fx%3D1");
        if user {
            request.header("sec-fetch-user", "?1").send()
        } else {
            request.send()
        }
    };
    let own = format!("https://{host}");
    for (origin, mode, user) in [
        ("https://evil.example".to_owned(), "navigate", true),
        (own.clone(), "cors", false),
        (own.clone(), "navigate", false),
    ] {
        assert_eq!(
            wake(origin, mode, user).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    assert!(s.pods.woken.lock().unwrap().is_empty());
    let woke = wake(own, "navigate", true).await.unwrap();
    assert_eq!(woke.status(), StatusCode::SEE_OTHER);
    assert_eq!(woke.headers()[header::LOCATION], "/app?x=1");
    assert_eq!(*s.pods.woken.lock().unwrap(), [s.session]);

    // A stopped one too.
    db::set_phase(&s.pool, s.session, Phase::Stopped)
        .await
        .unwrap();
    assert_eq!(
        s.get(&host, "/", &cookie).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_port_nothing_listens_on_gets_its_own_page(pool: PgPool) {
    let mut s = setup(pool).await;
    // Nothing listens where the fake pods connect.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    s.pods = Arc::new(FakePods {
        server: addr,
        opens: AtomicUsize::new(0),
        woken: Mutex::default(),
    });
    let previews = Previews::new(
        DOMAIN.into(),
        s.pool.clone(),
        s.pods.clone(),
        s.shown.clone(),
        s.blobs.clone(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    s.addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, previews.router()).await });
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    let page = s.get(&host, "/", &cookie).await;
    assert_eq!(page.status(), StatusCode::BAD_GATEWAY);
    assert!(
        page.text()
            .await
            .unwrap()
            .contains("Nothing is listening on port 5173")
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn ending_logins_while_a_token_is_traded_leaves_no_login(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let token = s.mint("dev", &host, "/").await;

    // Ending the owner's logins holds their lock while the token is traded: the trade waits, then finds it used up.
    let mut ending = s.pool.begin().await.unwrap();
    db::lock_owner_previews(&mut ending, "dev").await.unwrap();
    let trade = tokio::spawn({
        let pool = s.pool.clone();
        let host = host.clone();
        async move { consume_token(&pool, &token, &host).await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!trade.is_finished(), "the trade didn't wait for the ending");
    sqlx::query("delete from preview_tokens where owner = 'dev'")
        .execute(&mut *ending)
        .await
        .unwrap();
    sqlx::query("delete from preview_logins where owner = 'dev'")
        .execute(&mut *ending)
        .await
        .unwrap();
    ending.commit().await.unwrap();
    assert_eq!(trade.await.unwrap(), None);
    let logins: i64 = sqlx::query_scalar("select count(*) from preview_logins")
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(logins, 0);

    // The same for a session's, as deleting or archiving it ends them.
    let token = s.mint("dev", &host, "/").await;
    let mut ending = s.pool.begin().await.unwrap();
    db::lock_session_previews(&mut ending, s.session)
        .await
        .unwrap();
    let trade = tokio::spawn({
        let pool = s.pool.clone();
        let host = host.clone();
        async move { consume_token(&pool, &token, &host).await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !trade.is_finished(),
        "the trade didn't wait for the session's ending"
    );
    sqlx::query("update sessions set archived_at = now() where id = $1")
        .bind(s.session)
        .execute(&mut *ending)
        .await
        .unwrap();
    ending.commit().await.unwrap();
    assert_eq!(trade.await.unwrap(), None);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_archived_session_s_port_opens_to_no_login(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    let token = s.mint("dev", &host, "/").await;
    db::set_archived(&s.pool, s.session).await.unwrap();
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(s.auth(&host, &token).await.status(), StatusCode::FORBIDDEN);

    // Even a login that outlived the archive opens nothing.
    sqlx::query("update sessions set archived_at = null where id = $1")
        .bind(s.session)
        .execute(&s.pool)
        .await
        .unwrap();
    let cookie = s.login(&host).await;
    sqlx::query("update sessions set archived_at = now() where id = $1")
        .bind(s.session)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(
        s.get(&host, "/echo", &cookie).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_websocket_closes_at_its_login_s_expiry_even_while_a_check_is_stalled(pool: PgPool) {
    let s = setup(pool).await;
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    sqlx::query("update preview_logins set expires_at = now() + interval '1 second'")
        .execute(&s.pool)
        .await
        .unwrap();
    let mut request = format!("ws://{host}/ws").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::client_async(request, tcp).await.unwrap();
    socket
        .send(tungstenite::Message::Text("hello".into()))
        .await
        .unwrap();
    assert!(matches!(
        socket.next().await,
        Some(Ok(tungstenite::Message::Text(_)))
    ));

    // Every check of the login now waits on this lock, until after the expiry.
    let mut stall = s.pool.begin().await.unwrap();
    sqlx::query("lock table preview_logins in access exclusive mode")
        .execute(&mut *stall)
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                None | Some(Err(_)) | Some(Ok(tungstenite::Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    stall.rollback().await.unwrap();
    assert!(closed.is_ok(), "the WebSocket outlived its login's expiry");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_wake_whose_login_ends_while_its_form_is_sent_wakes_nothing(pool: PgPool) {
    let s = setup(pool).await;
    db::set_phase(&s.pool, s.session, Phase::Parked)
        .await
        .unwrap();
    let host = s.host(5173);
    let cookie = s.login(&host).await;
    let (send, sent) = tokio::sync::oneshot::channel::<()>();
    let body = futures::stream::once(async move {
        let _ = sent.await;
        Ok::<_, std::io::Error>("path=%2F")
    });
    let request = s
        .client(&host)
        .post(s.url(&host, WAKE))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, format!("https://{host}"))
        .header("sec-fetch-site", "same-origin")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-user", "?1")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(reqwest::Body::wrap_stream(body))
        .send();
    let waking = tokio::spawn(request);
    tokio::time::sleep(Duration::from_millis(200)).await;
    end_all(&s.pool, "dev").await.unwrap();
    send.send(()).unwrap();
    let answer = waking.await.unwrap().unwrap();
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    assert!(s.pods.woken.lock().unwrap().is_empty());
}

impl Setup {
    /// Has the session show `path`, with `bytes` in its workspace, returning the shown id.
    async fn show(&self, path: &str, bytes: &[u8]) -> Uuid {
        self.files
            .lock()
            .insert(format!("work/{path}"), bytes.to_vec());
        let row = db::get_session(&self.pool, self.session)
            .await
            .unwrap()
            .unwrap();
        let answer = self.shown.show(&row, path, None).await.unwrap();
        let start = answer.find("(shown ").unwrap() + "(shown ".len();
        answer[start..start + 36].parse().unwrap()
    }
}

impl FakeFiles {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<u8>>> {
        self.files.lock().unwrap()
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_files_host_serves_each_shown_file_with_its_type_and_the_preview_policy(pool: PgPool) {
    let s = setup(pool).await;
    let html = s
        .show("out/page.html", b"<script>parent.document</script>")
        .await;
    let svg = s
        .show(
            "out/chart.svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        )
        .await;
    let notes = s.show("notes.md", b"# notes").await;
    let blob = s.show("data.bin", b"\x00\x01").await;
    let host = files_host(DOMAIN, s.session);
    let cookie = s.login(&host).await;

    let page = s.get(&host, &format!("/{html}/page.html"), &cookie).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CONTENT_TYPE], "text/html");
    assert_eq!(page.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    let policy = page.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(
        policy.contains(&format!("frame-ancestors {UI}")),
        "{policy}"
    );
    assert!(policy.contains("connect-src 'self'"), "{policy}");
    assert_eq!(
        page.text().await.unwrap(),
        "<script>parent.document</script>"
    );

    let chart = s.get(&host, &format!("/{svg}/chart.svg"), &cookie).await;
    assert_eq!(chart.headers()[header::CONTENT_TYPE], "image/svg+xml");
    let text = s.get(&host, &format!("/{notes}/notes.md"), &cookie).await;
    assert_eq!(
        text.headers()[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    let other = s.get(&host, &format!("/{blob}/data.bin"), &cookie).await;
    assert_eq!(
        other.headers()[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert!(
        other.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );

    // Only the file itself: a page's links to files beside it, or another name, find nothing.
    let reads = s.files.reads.load(Ordering::SeqCst);
    let beside = s.get(&host, &format!("/{html}/style.css"), &cookie).await;
    assert_eq!(beside.status(), StatusCode::NOT_FOUND);
    // Refused before the page is read again for it.
    assert_eq!(s.files.reads.load(Ordering::SeqCst), reads);
    let unknown = s
        .get(&host, &format!("/{}/page.html", Uuid::new_v4()), &cookie)
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let root = s.get(&host, "/", &cookie).await;
    assert_eq!(root.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_files_host_needs_its_own_login_and_answers_a_retracted_file_with_410(pool: PgPool) {
    let s = setup(pool).await;
    let id = s.show("page.html", b"<p>hi</p>").await;
    let host = files_host(DOMAIN, s.session);
    let path = format!("/{id}/page.html");

    // A port's login doesn't open the files host.
    let port_cookie = s.login(&s.host(5173)).await;
    let refused = s.get(&host, &path, &port_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let cookie = s.login(&host).await;
    assert_eq!(s.get(&host, &path, &cookie).await.status(), StatusCode::OK);
    s.shown.retract(s.session, id, "wrong page").await.unwrap();
    let gone = s.get(&host, &path, &cookie).await;
    assert_eq!(gone.status(), StatusCode::GONE);
    assert!(gone.text().await.unwrap().contains("wrong page"));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_parked_sessions_files_are_served_from_their_copies(pool: PgPool) {
    let s = setup(pool).await;
    let id = s.show("page.html", b"<p>kept</p>").await;
    s.files.lock().clear();
    db::set_phase(&s.pool, s.session, Phase::Parked)
        .await
        .unwrap();
    let host = files_host(DOMAIN, s.session);
    let cookie = s.login(&host).await;
    let page = s.get(&host, &format!("/{id}/page.html"), &cookie).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.headers().contains_key(crate::shown::COPY_HEADER));
    assert_eq!(page.text().await.unwrap(), "<p>kept</p>");
}

/// A publication's snapshot is reviewed on its session's files host, away from the UI's origin: a site's page and its
/// assets at their paths, with no scripts; another session's snapshot, or a path it doesn't have, isn't there.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_files_host_serves_a_snapshot_for_review(pool: PgPool) {
    use sloppod_contracts::blob::{BlobKey, BlobStore};
    use sloppod_db::publications as records;
    let s = setup(pool).await;
    let shown = s
        .show("site/index.html", b"<link rel=stylesheet href=style.css>")
        .await;
    let snapshot = |session| records::Snapshot {
        id: Uuid::now_v7(),
        owner: "dev".into(),
        session_id: session,
        shown_id: shown,
        name: "index.html".into(),
        content_type: "text/html".into(),
        size: 40,
        created_at: chrono::Utc::now(),
        site: true,
        files: 2,
    };
    let ours = snapshot(s.session);
    assert!(
        records::add_snapshot(&s.pool, &ours, u64::MAX)
            .await
            .unwrap()
    );
    records::add_snapshot_files(
        &s.pool,
        &[records::SnapshotFile {
            snapshot_id: ours.id,
            n: 1,
            path: "css/style.css".into(),
            content_type: "text/css".into(),
            size: 4,
        }],
    )
    .await
    .unwrap();
    s.blobs
        .put(&BlobKey::published(ours.id), b"<p>".to_vec())
        .await
        .unwrap();
    s.blobs
        .put(&BlobKey::published_file(ours.id, 1), b"p {}".to_vec())
        .await
        .unwrap();
    let other_session = sloppod_db::test_util::session(&s.pool, "dev").await;
    let theirs = snapshot(other_session);
    assert!(
        records::add_snapshot(&s.pool, &theirs, u64::MAX)
            .await
            .unwrap()
    );
    s.blobs
        .put(&BlobKey::published(theirs.id), b"<p>".to_vec())
        .await
        .unwrap();
    let host = files_host(DOMAIN, s.session);
    let cookie = s.login(&host).await;

    let page = s
        .get(
            &host,
            &format!("/published/{}/index.html", ours.id),
            &cookie,
        )
        .await;
    assert_eq!(page.status(), StatusCode::OK);
    let policy = page.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    // Its assets come from the reviewed snapshot's own prefix on the files host (with the test server's port).
    let assets = policy
        .split("img-src ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap();
    assert!(assets.starts_with(&format!("http://{host}")), "{assets}");
    assert!(
        assets.ends_with(&format!("/published/{}/", ours.id)),
        "{assets}"
    );
    assert_eq!(policy, crate::publications::review_policy(UI, Some(assets)));
    assert!(!policy.contains("'self'"), "{policy}");
    assert!(!policy.contains("script"), "{policy}");
    assert_eq!(page.text().await.unwrap(), "<p>");
    let style = s
        .get(
            &host,
            &format!("/published/{}/css/style.css", ours.id),
            &cookie,
        )
        .await;
    assert_eq!(style.status(), StatusCode::OK);
    assert_eq!(style.headers()[header::CONTENT_TYPE], "text/css");

    for path in [
        format!("/published/{}/index.html", theirs.id),
        format!("/published/{}/../index.html", ours.id),
        format!("/published/{}/nope.css", ours.id),
        "/published/not-an-id/index.html".to_owned(),
    ] {
        assert_eq!(
            s.get(&host, &path, &cookie).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_files_host_serves_a_shown_file_s_viewer_and_the_viewers_scripts(pool: PgPool) {
    let s = setup(pool).await;
    let id = s.show("out/part.stl", b"solid part\nendsolid part\n").await;
    let host = files_host(DOMAIN, s.session);
    let cookie = s.login(&host).await;

    let reads = s.files.reads.load(Ordering::SeqCst);
    let page = s
        .get(
            &host,
            &format!("/_sloppod/view/{id}/part.stl?theme=dark"),
            &cookie,
        )
        .await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(
        page.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(page.headers()[header::REFERRER_POLICY], "no-referrer");
    let policy = page.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        policy.contains(&format!("frame-ancestors {UI}")),
        "{policy}"
    );
    assert_eq!(page.text().await.unwrap(), VIEWER_PAGE);
    // The page reads the file itself: serving it reads nothing.
    assert_eq!(s.files.reads.load(Ordering::SeqCst), reads);

    let script = s
        .get(&host, "/_sloppod/viewers/assets/index-abc.js", &cookie)
        .await;
    assert_eq!(script.status(), StatusCode::OK);
    assert!(
        script.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    assert!(
        script
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
    assert_eq!(script.text().await.unwrap(), "run()");

    // Only the record's own name, a real shown id, and the build's own files.
    for path in [
        format!("/_sloppod/view/{id}/other.stl"),
        format!("/_sloppod/view/{}/part.stl", Uuid::new_v4()),
        "/_sloppod/viewers/assets/../../index.html".to_owned(),
        "/_sloppod/viewers/assets/%2e%2e/index.html".to_owned(),
        "/_sloppod/viewers/assets/missing.js".to_owned(),
    ] {
        assert_eq!(
            s.get(&host, &path, &cookie).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    // Not without the files host's login, and not on a port's host.
    let port_cookie = s.login(&s.host(5173)).await;
    let refused = s
        .get(
            &host,
            &format!("/_sloppod/view/{id}/part.stl"),
            &port_cookie,
        )
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let on_port = s
        .get(
            &s.host(5173),
            &format!("/_sloppod/view/{id}/part.stl"),
            &port_cookie,
        )
        .await;
    assert_eq!(on_port.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_retracted_file_s_viewer_answers_410(pool: PgPool) {
    let s = setup(pool).await;
    let id = s.show("part.stl", b"solid part\nendsolid part\n").await;
    let host = files_host(DOMAIN, s.session);
    let cookie = s.login(&host).await;
    s.shown.retract(s.session, id, "wrong part").await.unwrap();
    let gone = s
        .get(&host, &format!("/_sloppod/view/{id}/part.stl"), &cookie)
        .await;
    assert_eq!(gone.status(), StatusCode::GONE);
    assert!(gone.text().await.unwrap().contains("wrong part"));
}
