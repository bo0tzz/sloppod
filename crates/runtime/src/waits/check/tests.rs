use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::HeaderMap;
use axum::routing::get;

use super::*;

/// A module whose `check` runs `body`, with `text` at address 0 of its memory and `$put`, which copies bytes of its
/// memory into a new block of Extism's.
fn module(text: &str, body: &str) -> Vec<u8> {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    let len = text.len();
    let body = body.replace("LEN", &len.to_string());
    wat::parse_str(format!(
        r#"(module
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "length" (func $length (param i64) (result i64)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (import "extism:host/env" "http_request" (func $http_request (param i64 i64) (result i64)))
  (import "extism:host/env" "http_status_code" (func $http_status (result i32)))
  (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "{escaped}")
  (func $put (param $at i32) (param $len i32) (result i64)
    (local $block i64) (local $i i32)
    (local.set $block (call $alloc (i64.extend_i32_u (local.get $len))))
    (block $done (loop $next
      (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
      (call $store_u8
        (i64.add (local.get $block) (i64.extend_i32_u (local.get $i)))
        (i32.load8_u (i32.add (local.get $at) (local.get $i))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $next)))
    (local.get $block))
  (func (export "check") (result i32)
    (local $r i64)
    {body}
    (i32.const 0)))"#
    ))
    .unwrap()
}

/// Outputs `text`.
fn says(text: &str) -> Vec<u8> {
    module(
        text,
        "(call $output_set (call $put (i32.const 0) (i32.const LEN)) (i64.const LEN))",
    )
}

/// Makes the request `request` (a PDK's JSON) and outputs its answer's body.
fn fetches(request: &Value) -> Vec<u8> {
    module(
        &request.to_string(),
        "(local.set $r (call $http_request (call $put (i32.const 0) (i32.const LEN)) (i64.const 0)))
         (call $output_set (local.get $r) (call $length (local.get $r)))",
    )
}

fn settings() -> Settings {
    Settings {
        timeout: Duration::from_secs(2),
        memory_bytes: 16 << 20,
        requests: 2,
        response_bytes: 1024,
    }
}

/// Decides every request the same way, and keeps what it was asked.
struct Fixed {
    decision: Decision,
    asked: Mutex<Vec<(HttpRequest, Option<IpAddr>)>>,
}

impl Fixed {
    fn new(decision: Decision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Egress for Fixed {
    async fn decide(&self, request: &HttpRequest, destination: Option<IpAddr>) -> Decision {
        self.asked
            .lock()
            .unwrap()
            .push((request.clone(), destination));
        self.decision.clone()
    }
}

async fn run_local(
    module: Vec<u8>,
    config: &Value,
    egress: Arc<dyn Egress>,
) -> Result<Said, String> {
    run(module.into(), config, settings(), Network::local(), egress).await
}

fn allowed() -> Arc<Fixed> {
    Fixed::new(Decision::allow())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_says_whether_to_wake() {
    let said = run_local(
        says(r#"{"wake": true, "note": "  v1.3.0 is out  "}"#),
        &json!({}),
        allowed(),
    )
    .await
    .unwrap();
    assert_eq!(
        said,
        Said {
            wake: true,
            note: Some("v1.3.0 is out".into())
        }
    );
    let said = run_local(says(r#"{"wake": false}"#), &json!({}), allowed())
        .await
        .unwrap();
    assert_eq!(
        said,
        Said {
            wake: false,
            note: None
        }
    );
    let wrong = run_local(says("yes"), &json!({}), allowed())
        .await
        .unwrap_err();
    assert!(wrong.contains("has to output JSON"), "{wrong}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_is_bounded() {
    let forever = module("", "(loop $l (br $l))");
    let slow = run_local(forever, &json!({}), allowed()).await.unwrap_err();
    assert!(slow.contains("longer than 2s"), "{slow}");
    let greedy = module(
        "",
        "(if (i32.eq (memory.grow (i32.const 512)) (i32.const -1)) (then unreachable))",
    );
    assert!(run_local(greedy, &json!({}), allowed()).await.is_err());
    let sleepy = module(
        "",
        "(drop (call $poll (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)))",
    );
    let sleepy = run_local(sleepy, &json!({}), allowed()).await.unwrap_err();
    assert!(sleepy.contains("can't sleep"), "{sleepy}");
    // A start function runs before the timeout does.
    let starts_forever = wat::parse_str(
        r#"(module (func $start (loop $l (br $l))) (start $start) (func (export "check") (result i32) (i32.const 0)))"#,
    )
    .unwrap();
    let stuck = run_local(starts_forever, &json!({}), allowed())
        .await
        .unwrap_err();
    assert!(stuck.contains("fuel"), "{stuck}");
    let failing = module("", "unreachable");
    assert!(run_local(failing, &json!({}), allowed()).await.is_err());
}

#[test]
fn only_modules_within_bounds_are_checks() {
    assert!(validate(&says(r#"{"wake": false}"#)).is_ok());
    assert!(
        validate(b"(module)")
            .unwrap_err()
            .contains("compiled WebAssembly")
    );
    assert!(validate(&vec![0; MODULE_LIMIT + 1]).is_err());
    let unbounded = wat::parse_str(
        r#"(module (table 1 funcref) (func (export "check") (result i32) (i32.const 0)))"#,
    )
    .unwrap();
    assert!(validate(&unbounded).unwrap_err().contains("no maximum"));
    let bounded = wat::parse_str(
        r#"(module (table 1 8 funcref) (func (export "check") (result i32) (i32.const 0)))"#,
    )
    .unwrap();
    assert!(validate(&bounded).is_ok());
    // Each within the limit, but not all of them together.
    let tables: String = (0..4)
        .map(|_| format!("(table {TABLE_LIMIT} {TABLE_LIMIT} funcref)"))
        .collect();
    let many = wat::parse_str(format!(
        r#"(module {tables} (func (export "check") (result i32) (i32.const 0)))"#
    ))
    .unwrap();
    assert!(validate(&many).unwrap_err().contains("for all of them"));
    let gc = wat::parse_str(
        r#"(module (type $s (struct (field i32))) (func (export "check") (result i32) (drop (struct.new $s (i32.const 1))) (i32.const 0)))"#,
    )
    .unwrap();
    assert!(validate(&gc).is_err());
    let threads = wat::parse_str(r#"(module (memory 1 1 shared))"#).unwrap();
    assert!(validate(&threads).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_without_check_is_refused() {
    let none =
        wat::parse_str(r#"(module (func (export "other") (result i32) (i32.const 0)))"#).unwrap();
    let refused = run_local(none, &json!({}), allowed()).await.unwrap_err();
    assert!(refused.contains("no `check`"), "{refused}");
}

/// A server on loopback whose `/said` answers with what the check should say, naming the `authorization` it got,
/// `/big` more than a run may read and `/away` a redirect. It counts what reaches it.
async fn server() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let app = axum::Router::new()
        .route(
            "/said",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("none")
                    .to_owned();
                json!({"wake": true, "note": auth}).to_string()
            }),
        )
        .route("/big", get(|| async { "x".repeat(4096) }))
        .route(
            "/away",
            get(|| async { axum::response::Redirect::to("/said") }),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                counted.fetch_add(1, Ordering::SeqCst);
                next.run(request)
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, hits)
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_go_through_the_sessions_egress() {
    let (base, hits) = server().await;
    let egress = Fixed::new(Decision::allow_with(
        vec![("authorization".into(), "Bearer from-sloppod".into())],
        Vec::new(),
    ));
    let said = run_local(
        fetches(&json!({
            "url": format!("{base}/said?x=1"),
            "method": "get",
            "headers": {"Authorization": "Bearer from-the-module", "Host": "elsewhere", "Accept": "*/*"},
        })),
        &json!({}),
        egress.clone(),
    )
    .await
    .unwrap();
    // The decision's credential, not the module's.
    assert_eq!(said.note.as_deref(), Some("Bearer from-sloppod"));
    let asked = egress.asked.lock().unwrap();
    let (request, destination) = &asked[0];
    assert_eq!(request.method, "GET");
    assert_eq!(request.host, "127.0.0.1");
    assert_eq!(request.path, "/said?x=1");
    assert_eq!(
        request.headers.get("accept").map(String::as_str),
        Some("*/*")
    );
    assert!(!request.headers.contains_key("host"));
    assert_eq!(*destination, Some(IpAddr::from([127, 0, 0, 1])));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_the_egress_refuses_fails_the_run() {
    let (base, hits) = server().await;
    let egress = Fixed::new(Decision::deny(
        "sloppod: no request policy for 127.0.0.1.\n",
    ));
    let refused = run_local(
        fetches(&json!({"url": format!("{base}/said")})),
        &json!({}),
        egress,
    )
    .await
    .unwrap_err();
    // Sloppod's reason itself, not wrapped in the wasm backtrace.
    assert!(
        refused.starts_with("GET http://127.0.0.1:")
            && refused.ends_with("refused (403): sloppod: no request policy for 127.0.0.1."),
        "{refused}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_are_bounded() {
    let (base, _) = server().await;
    let big = run_local(
        fetches(&json!({"url": format!("{base}/big")})),
        &json!({}),
        allowed(),
    )
    .await
    .unwrap_err();
    assert!(big.contains("over 1024 bytes"), "{big}");
    // A redirect is answered as it is, not followed.
    let away = run_local(
        fetches(&json!({"url": format!("{base}/away")})),
        &json!({}),
        allowed(),
    )
    .await
    .unwrap_err();
    assert!(away.contains("has to output JSON"), "{away}");
    let twice = module(
        &json!({"url": format!("{base}/said")}).to_string(),
        "(drop (call $http_request (call $put (i32.const 0) (i32.const LEN)) (i64.const 0)))
         (drop (call $http_request (call $put (i32.const 0) (i32.const LEN)) (i64.const 0)))
         (drop (call $http_request (call $put (i32.const 0) (i32.const LEN)) (i64.const 0)))",
    );
    let many = run_local(twice, &json!({}), allowed()).await.unwrap_err();
    assert!(many.contains("at most 2 requests"), "{many}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_https_to_public_addresses() {
    let egress = allowed();
    for (url, why) in [
        ("http://example.com/", "https only"),
        ("https://user:pw@example.com/", "credentials"),
        ("https://example.com:8443/", "port 443"),
        ("https://127.0.0.1/", "no public address"),
        ("https://10.0.0.1/", "no public address"),
        ("https://[::1]/", "no public address"),
        (
            "https://169.254.169.254/latest/meta-data/",
            "no public address",
        ),
        ("https://localhost/", "no public address"),
    ] {
        let refused = run(
            fetches(&json!({"url": url})).into(),
            &json!({}),
            settings(),
            Network::public(),
            egress.clone(),
        )
        .await
        .unwrap_err();
        assert!(refused.contains(why), "{url}: {refused}");
    }
    // Those that got as far as the decision were decided without an address, and not made.
    assert!(
        egress
            .asked
            .lock()
            .unwrap()
            .iter()
            .all(|(_, to)| to.is_none())
    );
}

/// dev/e2e.sh's modules, built from their text (`wasm-tools parse x.wat -o x.wasm`), do what it expects of them.
#[tokio::test(flavor = "multi_thread")]
async fn the_end_to_end_tests_modules() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dev/checks");
    let built = |name: &str| {
        let module = std::fs::read(dir.join(format!("{name}.wasm"))).unwrap();
        assert_eq!(
            module,
            wat::parse_file(dir.join(format!("{name}.wat"))).unwrap(),
            "{name}.wasm is out of date"
        );
        module
    };
    let said = run_local(built("wake"), &json!({}), allowed())
        .await
        .unwrap();
    assert_eq!(
        said,
        Said {
            wake: true,
            note: Some("e2e: it's out".into())
        }
    );
    let slow = run_local(built("slow"), &json!({}), allowed())
        .await
        .unwrap_err();
    assert!(slow.contains("longer than"), "{slow}");
    let egress = Fixed::new(Decision::deny(
        "sloppod: no request policy for example.com.\n",
    ));
    let denied = run_local(built("denied"), &json!({}), egress.clone())
        .await
        .unwrap_err();
    assert!(
        denied.contains("sloppod: no request policy for example.com."),
        "{denied}"
    );
    assert_eq!(egress.asked.lock().unwrap()[0].0.host, "example.com");
}

/// Decides nothing, ever.
struct Stalled;

#[async_trait]
impl Egress for Stalled {
    async fn decide(&self, _: &HttpRequest, _: Option<IpAddr>) -> Decision {
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_decision_fails_the_run_in_its_time() {
    let started = Instant::now();
    let stalled = run_local(
        fetches(&json!({"url": "http://127.0.0.1:1/"})),
        &json!({}),
        Arc::new(Stalled),
    )
    .await
    .unwrap_err();
    assert!(stalled.contains("took longer than"), "{stalled}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}
