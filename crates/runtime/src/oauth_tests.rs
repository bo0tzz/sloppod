//! The OAuth client against a mock MCP server and authorization server on loopback: discovery and its orders, choosing
//! a client, refreshing (once across concurrent requests, a revoked refresh token, a transient failure) and the proxy's
//! use of the tokens, which never forwards the agent's own `Authorization`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::credentials::{Access, Credentials, Issued, Refusal};
use crate::proxy::Reach;

/// What the mock does, and what it saw.
#[derive(Default)]
struct Mock {
    base: String,
    /// The MCP server's `401` names its resource metadata (at `/prm`), with a scope.
    challenge: bool,
    /// Resource metadata at the well-known URI with the server's path; it's always at the root.
    metadata_at_path: bool,
    /// The resource the metadata names, if not the server's own URL.
    resource: Option<String>,
    /// The issuer's path: with one, its metadata is only where OpenID Connect Discovery puts it, and RFC 8414's
    /// place has a document naming another issuer.
    issuer_path: &'static str,
    cimd: bool,
    dcr: bool,
    no_s256: bool,
    /// How the token endpoint answers refreshes: `None` well, else with this error (`"503"` for a server error).
    refresh_error: Option<&'static str>,
    /// The `expires_in` of refreshed tokens, if not an hour's.
    refresh_expires_in: Option<i64>,
    /// The server answers `403 insufficient_scope` to every request.
    insufficient: bool,
    /// The server refuses every token.
    refuse_all: bool,
    good_tokens: HashSet<String>,
    good_refresh: HashSet<String>,
    issued: usize,
    refreshes: usize,
    /// The `Authorization` each request to the MCP server came with, and its cookie.
    seen: Vec<(Option<String>, Option<String>)>,
    /// The fetches the sign-in made, in order.
    fetched: Vec<String>,
}

type Shared = Arc<Mutex<Mock>>;

impl Mock {
    fn issuer(&self) -> String {
        format!("{}{}", self.base, self.issuer_path)
    }

    fn issue(&mut self) -> Value {
        self.issued += 1;
        let access = format!("access-{}", self.issued);
        let refresh = format!("refresh-{}", self.issued);
        self.good_tokens.insert(access.clone());
        self.good_refresh.insert(refresh.clone());
        json!({"access_token": access, "token_type": "Bearer", "expires_in": 3600, "refresh_token": refresh})
    }
}

async fn handle(
    AxumState(mock): AxumState<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut mock = mock.lock().unwrap();
    let path = uri.path().to_owned();
    let json_of = |v: Value| axum::Json(v).into_response();
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&body).into_owned().collect();
    let field = |name: &str| form.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
    let base = mock.base.clone();
    let issuer = mock.issuer();
    if method == Method::GET {
        mock.fetched.push(path.clone());
    }
    match (method.as_str(), path.as_str()) {
        ("POST", "/mcp") => {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let cookie = headers
                .get("cookie")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            mock.seen.push((auth.clone(), cookie));
            let token = auth.as_deref().and_then(|a| a.strip_prefix("Bearer "));
            if let Some(token) = token
                && !mock.refuse_all
                && mock.good_tokens.contains(token)
            {
                if mock.insufficient {
                    return (
                        StatusCode::FORBIDDEN,
                        [(
                            "www-authenticate",
                            r#"Bearer error="insufficient_scope", scope="write admin""#,
                        )],
                    )
                        .into_response();
                }
                return json_of(json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
            }
            let challenge = if mock.challenge {
                format!(r#"Bearer realm="mcp", resource_metadata="{base}/prm", scope="read write""#)
            } else {
                "Bearer".to_owned()
            };
            (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response()
        }
        ("GET", "/prm")
        | ("GET", "/.well-known/oauth-protected-resource")
        | ("GET", "/.well-known/oauth-protected-resource/mcp") => {
            if path == "/prm" && !mock.challenge || path.ends_with("/mcp") && !mock.metadata_at_path
            {
                return StatusCode::NOT_FOUND.into_response();
            }
            let resource = mock.resource.clone().unwrap_or(format!("{base}/mcp"));
            json_of(json!({
                "resource": resource,
                "authorization_servers": [issuer],
                "scopes_supported": ["from-metadata"],
                "found_at": path,
            }))
        }
        ("GET", p)
            if p.starts_with("/.well-known/oauth-authorization-server")
                || p.starts_with("/.well-known/openid-configuration")
                || p.ends_with("/.well-known/openid-configuration") =>
        {
            let wanted = if mock.issuer_path.is_empty() {
                "/.well-known/oauth-authorization-server".to_owned()
            } else {
                format!("/.well-known/openid-configuration{}", mock.issuer_path)
            };
            let decoy = !mock.issuer_path.is_empty()
                && p == format!(
                    "/.well-known/oauth-authorization-server{}",
                    mock.issuer_path
                );
            if p != wanted && !decoy {
                return StatusCode::NOT_FOUND.into_response();
            }
            let mut document = json!({
                "issuer": if decoy { format!("{base}/someone-else") } else { issuer.clone() },
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "revocation_endpoint": format!("{base}/revoke"),
                "code_challenge_methods_supported": if mock.no_s256 { json!(["plain"]) } else { json!(["S256"]) },
                "scopes_supported": ["read", "write", "offline_access"],
                "authorization_response_iss_parameter_supported": true,
            });
            if mock.cimd {
                document["client_id_metadata_document_supported"] = json!(true);
            }
            if mock.dcr {
                document["registration_endpoint"] = json!(format!("{base}/register"));
            }
            json_of(document)
        }
        ("POST", "/register") => {
            let request: Value = serde_json::from_slice(&body).unwrap_or_default();
            assert_eq!(request["application_type"], "web");
            assert_eq!(request["token_endpoint_auth_method"], "none");
            (
                StatusCode::CREATED,
                axum::Json(json!({"client_id": "registered-client"})),
            )
                .into_response()
        }
        ("POST", "/token") => match field("grant_type").as_deref() {
            Some("authorization_code") => {
                let answer = mock.issue();
                json_of(answer)
            }
            Some("refresh_token") => {
                mock.refreshes += 1;
                assert_eq!(field("resource"), Some(format!("{base}/mcp")));
                match mock.refresh_error {
                    Some("503") => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    Some(error) => (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error": error, "error_description": "revoked"})),
                    )
                        .into_response(),
                    None => {
                        let refresh = field("refresh_token").unwrap_or_default();
                        if !mock.good_refresh.remove(&refresh) {
                            return (
                                StatusCode::BAD_REQUEST,
                                axum::Json(json!({"error": "invalid_grant"})),
                            )
                                .into_response();
                        }
                        let mut answer = mock.issue();
                        if let Some(expires_in) = mock.refresh_expires_in {
                            answer["expires_in"] = json!(expires_in);
                        }
                        json_of(answer)
                    }
                }
            }
            _ => StatusCode::BAD_REQUEST.into_response(),
        },
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve(mock: Mock) -> Shared {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let shared = Arc::new(Mutex::new(Mock { base, ..mock }));
    let app = Router::new().fallback(handle).with_state(shared.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    shared
}

fn reach() -> Reach {
    Reach::local(Duration::from_secs(10))
}

fn base(mock: &Shared) -> String {
    mock.lock().unwrap().base.clone()
}

fn mcp(mock: &Shared) -> String {
    format!("{}/mcp", base(mock))
}

#[test]
fn resources_compare_in_canonical_form() {
    assert!(same_resource(
        "HTTPS://Example.com:443/mcp",
        "https://example.com/mcp"
    ));
    assert!(same_resource(
        "https://example.com/mcp#x",
        "https://example.com/mcp"
    ));
    assert!(same_resource(
        "http://mcp.svc:8080/mcp",
        "http://MCP.svc:8080/mcp"
    ));
    // A trailing slash is another resource to a server that tells them apart.
    assert!(!same_resource(
        "https://example.com/mcp",
        "https://example.com/mcp/"
    ));
    assert!(!same_resource(
        "https://example.com/MCP",
        "https://example.com/mcp"
    ));
    assert!(!same_resource(
        "https://example.com/mcp",
        "http://example.com/mcp"
    ));
    assert!(!same_resource(
        "ftp://example.com/mcp",
        "ftp://example.com/mcp"
    ));
}

#[test]
fn the_document_names_sloppod_as_a_public_client_at_its_public_url() {
    let document = document("https://sloppod.example.com", "sloppod");
    assert_eq!(
        document["client_id"],
        "https://sloppod.example.com/oauth/client"
    );
    assert_eq!(
        document["redirect_uris"],
        json!(["https://sloppod.example.com/oauth/callback"])
    );
    assert_eq!(document["token_endpoint_auth_method"], "none");
    assert_eq!(
        document["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );
}

#[tokio::test]
async fn discovery_follows_the_challenge_s_resource_metadata() {
    let mock = serve(Mock {
        challenge: true,
        cimd: true,
        ..Default::default()
    })
    .await;
    let base = base(&mock);
    let found = discover(&reach(), true, &format!("{base}/mcp"), None)
        .await
        .unwrap();
    assert_eq!(found.resource, format!("{base}/mcp"));
    assert_eq!(found.issuer, base);
    // The challenge's scope comes first, and offline_access is added since the server offers it.
    assert_eq!(found.scopes(None), ["read", "write", "offline_access"]);
    let fetched = mock.lock().unwrap().fetched.clone();
    assert_eq!(fetched[0], "/prm", "{fetched:?}");
}

#[tokio::test]
async fn without_a_challenge_the_well_known_uris_are_tried_path_first() {
    let mock = serve(Mock {
        metadata_at_path: true,
        cimd: true,
        ..Default::default()
    })
    .await;
    let base = base(&mock);
    let found = discover(&reach(), true, &format!("{base}/mcp"), None)
        .await
        .unwrap();
    // No challenge scope: the resource metadata's scopes.
    assert_eq!(found.scopes(None), ["from-metadata", "offline_access"]);
    assert_eq!(
        mock.lock().unwrap().fetched[0],
        "/.well-known/oauth-protected-resource/mcp"
    );

    let mock = serve(Mock {
        cimd: true,
        ..Default::default()
    })
    .await;
    let base = self::base(&mock);
    discover(&reach(), true, &format!("{base}/mcp"), None)
        .await
        .unwrap();
    let fetched = mock.lock().unwrap().fetched.clone();
    assert_eq!(
        &fetched[..2],
        [
            "/.well-known/oauth-protected-resource/mcp",
            "/.well-known/oauth-protected-resource"
        ]
    );
}

#[tokio::test]
async fn an_issuer_with_a_path_is_looked_up_in_the_spec_s_order_and_must_match() {
    let mock = serve(Mock {
        challenge: true,
        issuer_path: "/tenant",
        cimd: true,
        ..Default::default()
    })
    .await;
    let base = base(&mock);
    let found = discover(&reach(), true, &format!("{base}/mcp"), None)
        .await
        .unwrap();
    assert_eq!(found.issuer, format!("{base}/tenant"));
    let fetched = mock.lock().unwrap().fetched.clone();
    // RFC 8414's place names another issuer, so it isn't used; OIDC's with the path inserted is next.
    assert_eq!(
        &fetched[1..],
        [
            "/.well-known/oauth-authorization-server/tenant",
            "/.well-known/openid-configuration/tenant"
        ]
    );
}

#[tokio::test]
async fn metadata_for_another_resource_stops_the_sign_in() {
    let mock = serve(Mock {
        challenge: true,
        cimd: true,
        ..Default::default()
    })
    .await;
    let base = base(&mock);
    mock.lock().unwrap().resource = Some(format!("{base}/mcp/"));
    let why = discover(&reach(), true, &format!("{base}/mcp"), None)
        .await
        .unwrap_err();
    assert!(why.contains("describes another server"), "{why}");
}

#[tokio::test]
async fn an_authorization_server_without_s256_or_https_is_refused() {
    let mock = serve(Mock {
        challenge: true,
        no_s256: true,
        ..Default::default()
    })
    .await;
    let base = base(&mock);
    let why = discover(&reach(), true, &format!("{base}/mcp"), None)
        .await
        .unwrap_err();
    assert!(why.contains("S256"), "{why}");
    mock.lock().unwrap().no_s256 = false;
    // Outside tests, an http authorization server won't do.
    let why = discover(&reach(), false, &format!("{base}/mcp"), None)
        .await
        .unwrap_err();
    assert!(why.contains("isn't https"), "{why}");
}

fn found(cimd: bool, dcr: bool) -> Found {
    let mut metadata = json!({"issuer": "https://as.example", "token_endpoint_auth_methods_supported": ["client_secret_post"]});
    if cimd {
        metadata["client_id_metadata_document_supported"] = json!(true);
    }
    if dcr {
        metadata["registration_endpoint"] = json!("https://as.example/register");
    }
    Found {
        resource: "https://mcp.example/mcp".into(),
        issuer: "https://as.example".into(),
        metadata,
        challenged: None,
        resource_scopes: None,
    }
}

fn flow(issuer: &str, registration: Registration, client_id: &str) -> Flow {
    Flow {
        definition: Uuid::nil(),
        resource: "https://mcp.example/mcp".into(),
        issuer: issuer.into(),
        authorization_endpoint: format!("{issuer}/authorize"),
        token_endpoint: format!("{issuer}/token"),
        revocation_endpoint: None,
        client_id: client_id.into(),
        registration,
        token_auth: TokenAuth::None,
        scopes: vec!["read".into()],
    }
}

#[test]
fn a_client_is_chosen_in_the_spec_s_order() {
    let given = GivenClient {
        client_id: "by-hand".into(),
        client_secret: Some("shh".into()),
        issuer: "https://as.example".into(),
    };
    // A client the owner gives comes first, with its secret sent as the server prefers.
    assert_eq!(
        choose(&found(true, true), false, Some(&given), None),
        Choice::PreRegistered(
            "by-hand".into(),
            TokenAuth::ClientSecretPost,
            Some("shh".into())
        )
    );
    // Then one they gave before for this issuer.
    let before = flow("https://as.example", Registration::PreRegistered, "old");
    assert_eq!(
        choose(&found(true, true), false, None, Some((&before, None))),
        Choice::PreRegistered("old".into(), TokenAuth::None, None)
    );
    // Then CIMD, when the server says it takes it.
    assert_eq!(choose(&found(true, true), false, None, None), Choice::Cimd);
    // Then a client registered before with this issuer, else a new registration.
    let registered = flow("https://as.example", Registration::Dcr, "dcr-1");
    assert_eq!(
        choose(&found(false, true), false, None, Some((&registered, None))),
        Choice::Registered("dcr-1".into(), TokenAuth::None, None)
    );
    assert_eq!(
        choose(&found(false, true), false, None, None),
        Choice::Register("https://as.example/register".into())
    );
    // Else none works, and it says how to give one.
    assert!(matches!(
        choose(&found(false, false), false, None, None),
        Choice::None(why) if why.contains("neither")
    ));
    // A client given for another issuer isn't presented to this one.
    let elsewhere = flow("https://old-as.example", Registration::PreRegistered, "old");
    assert!(matches!(
        choose(&found(false, false), false, None, Some((&elsewhere, None))),
        Choice::None(why) if why.contains("belongs to the server that issued it")
    ));
    let registered_elsewhere = flow("https://old-as.example", Registration::Dcr, "dcr-1");
    assert_eq!(
        choose(
            &found(false, true),
            false,
            None,
            Some((&registered_elsewhere, None))
        ),
        Choice::Register("https://as.example/register".into())
    );
}

#[tokio::test]
async fn dynamic_registration_registers_a_public_web_client() {
    let mock = serve(Mock::default()).await;
    let base = base(&mock);
    let (id, auth, secret) = register(
        &reach(),
        &format!("{base}/register"),
        "https://sloppod.example.com",
        "sloppod",
    )
    .await
    .unwrap();
    assert_eq!(id, "registered-client");
    assert_eq!(auth, TokenAuth::None);
    assert_eq!(secret, None);
}

async fn credentials(db: PgPool) -> Credentials {
    use base64::Engine;
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    Credentials::new(db, crate::vault::Vault::from_base64(&key).unwrap())
        .await
        .unwrap()
}

/// A definition of the mock's server, signed in to with a token that `expires_in` seconds.
async fn signed_in_to(
    db: &PgPool,
    credentials: &Credentials,
    mock: &Shared,
    expires_in: i64,
) -> (Uuid, Uuid) {
    let base = base(mock);
    let definition = crate::definitions::create(
        db,
        "dev",
        &crate::definitions::NewDefinition {
            name: "files".into(),
            description: "Files".into(),
            mcp_url: format!("{base}/mcp"),
            credential_id: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    let mut answer = mock.lock().unwrap().issue();
    answer["expires_in"] = json!(expires_in);
    let issued: Issued = serde_json::from_value(answer).unwrap();
    let flow = Flow {
        definition: definition.id,
        ..flow(
            &base,
            Registration::Cimd,
            "https://sloppod.example.com/oauth/client",
        )
    };
    let flow = Flow {
        resource: format!("{base}/mcp"),
        ..flow
    };
    let row = credentials
        .signed_in("dev", "files", &flow, issued, None)
        .await
        .unwrap();
    crate::definitions::set_credential(db, "dev", definition.id, Some(row.id))
        .await
        .unwrap();
    (definition.id, row.id)
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_token_about_to_expire_is_refreshed_once_across_requests(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock::default()).await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 30).await;
    let reach = reach();
    let url = mcp(&mock);
    let (a, b) = tokio::join!(
        credentials.access(&reach, "dev", id, &url, None),
        credentials.access(&reach, "dev", id, &url, None)
    );
    assert_eq!(a.unwrap().token(), Some("access-2".to_owned()));
    assert_eq!(b.unwrap().token(), Some("access-2".to_owned()));
    assert_eq!(mock.lock().unwrap().refreshes, 1);
    // The new one is stored, with the rotated refresh token.
    let Access::Token(stored) = credentials
        .access(&reach, "dev", id, &url, None)
        .await
        .unwrap()
    else {
        panic!("no token");
    };
    assert_eq!(stored.token, "access-2");
    assert!(mock.lock().unwrap().good_refresh.contains("refresh-2"));
    // A token a server refused is refreshed whatever its expiry says, once.
    let refused = Some(stored.generation);
    let Access::Token(refreshed) = credentials
        .access(&reach, "dev", id, &url, refused)
        .await
        .unwrap()
    else {
        panic!("no token");
    };
    assert_eq!(refreshed.token, "access-3");
    assert_ne!(refreshed.generation, stored.generation);
    assert_eq!(
        credentials
            .access(&reach, "dev", id, &url, refused)
            .await
            .unwrap()
            .token(),
        Some("access-3".to_owned())
    );
    assert_eq!(mock.lock().unwrap().refreshes, 2);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_revoked_refresh_token_signs_the_credential_out(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock {
        refresh_error: Some("invalid_grant"),
        ..Default::default()
    })
    .await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 30).await;
    let reach = reach();
    let Access::Lapsed(why) = credentials
        .access(&reach, "dev", id, &mcp(&mock), None)
        .await
        .unwrap()
    else {
        panic!("not lapsed");
    };
    assert!(why.contains("invalid_grant"), "{why}");
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    assert!(crate::credentials::signed_out(&row).is_some());
    assert_eq!(credentials.signed_out_oauth("dev").await.unwrap().len(), 1);
    // It isn't tried again until the owner signs in.
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &mcp(&mock), None)
            .await
            .unwrap(),
        Access::Lapsed(_)
    ));
    assert_eq!(mock.lock().unwrap().refreshes, 1);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_refresh_that_fails_for_now_leaves_the_credential_as_it_was(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock {
        refresh_error: Some("503"),
        ..Default::default()
    })
    .await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 30).await;
    let reach = reach();
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &mcp(&mock), None)
            .await
            .unwrap(),
        Access::Transient(_)
    ));
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    assert!(crate::credentials::signed_out(&row).is_none());
    // Once the server is back, the next request refreshes.
    mock.lock().unwrap().refresh_error = None;
    assert_eq!(
        credentials
            .access(&reach, "dev", id, &mcp(&mock), None)
            .await
            .unwrap()
            .token(),
        Some("access-2".to_owned())
    );
}

/// A session's request to the server, sent through the proxy's path for a signed-in definition.
async fn through_proxy(
    credentials: &Credentials,
    mock: &Shared,
    id: Uuid,
) -> (StatusCode, Value, HeaderMap) {
    let base = base(mock);
    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/servers/files")
        .header("authorization", "Bearer the-agent-s-own")
        .header("cookie", "session=the-agent-s")
        .header("content-type", "application/json")
        .body(())
        .unwrap();
    let (parts, ()) = request.into_parts();
    let reach = reach();
    let url = format!("{base}/mcp");
    let body = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    let response = crate::definitions::signed_in(
        crate::definitions::Outgoing {
            reach: &reach,
            credentials,
            identity: &[],
            parts: &parts,
            url: &url,
            body: &body,
        },
        "files",
        &row,
        &url,
    )
    .await
    .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
        headers,
    )
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_proxy_attaches_the_sign_in_s_token_never_the_agent_s(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock::default()).await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 3600).await;
    let (status, _, _) = through_proxy(&credentials, &mock, id).await;
    assert_eq!(status, StatusCode::OK);
    let seen = mock.lock().unwrap().seen.clone();
    assert_eq!(seen, [(Some("Bearer access-1".to_owned()), None)]);

    // A token the server stopped taking is refreshed, and the request sent again once.
    mock.lock().unwrap().good_tokens.remove("access-1");
    let (status, _, _) = through_proxy(&credentials, &mock, id).await;
    assert_eq!(status, StatusCode::OK);
    let seen = mock.lock().unwrap().seen.clone();
    assert_eq!(
        seen[1..],
        [
            (Some("Bearer access-1".to_owned()), None),
            (Some("Bearer access-2".to_owned()), None)
        ]
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_server_that_refuses_a_fresh_token_gets_the_sign_in_error_not_a_401(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock {
        challenge: true,
        refuse_all: true,
        ..Default::default()
    })
    .await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 3600).await;
    let (status, body, headers) = through_proxy(&credentials, &mock, id).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(headers.get("www-authenticate").is_none());
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("the files server's sign-in has lapsed") && message.contains("Settings"),
        "{body}"
    );
    assert_eq!(body["error"]["data"]["code"], "unavailable");
    // Tried once more with a refreshed token, then given up on.
    assert_eq!(mock.lock().unwrap().seen.len(), 2);
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    assert!(crate::credentials::signed_out(&row).is_some());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn insufficient_scope_is_recorded_for_the_next_sign_in(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock {
        insufficient: true,
        ..Default::default()
    })
    .await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 3600).await;
    let (status, body, _) = through_proxy(&credentials, &mock, id).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("write admin"),
        "{body}"
    );
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    let mut challenged = crate::credentials::challenged(&row);
    challenged.sort();
    assert_eq!(challenged, ["admin", "write"]);
    // The next sign-in to the same issuer offers what it asked for before plus those.
    let base = base(&mock);
    let found = Found {
        resource: format!("{base}/mcp"),
        issuer: base.clone(),
        metadata: json!({"scopes_supported": ["offline_access"]}),
        challenged: None,
        resource_scopes: None,
    };
    let mut scopes = found.scopes(Some(&row));
    scopes.sort();
    assert_eq!(scopes, ["admin", "offline_access", "read", "write"]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_moved_server_gets_the_sign_in_error_and_no_token(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock::default()).await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 3600).await;
    let base = base(&mock);
    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/servers/files")
        .body(())
        .unwrap();
    let (parts, ()) = request.into_parts();
    let reach = reach();
    let moved = format!("{base}/mcp/");
    let body = Bytes::new();
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    let response = crate::definitions::signed_in(
        crate::definitions::Outgoing {
            reach: &reach,
            credentials: &credentials,
            identity: &[],
            parts: &parts,
            url: &moved,
            body: &body,
        },
        "files",
        &row,
        &moved,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(mock.lock().unwrap().seen.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn signing_in_again_replaces_the_same_credential(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock {
        refresh_error: Some("invalid_grant"),
        ..Default::default()
    })
    .await;
    let (definition, id) = signed_in_to(&db, &credentials, &mock, 30).await;
    let reach = reach();
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &mcp(&mock), None)
            .await
            .unwrap(),
        Access::Lapsed(_)
    ));
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    let flow = crate::credentials::oauth_flow(&row).unwrap();
    let issued: Issued = serde_json::from_value(mock.lock().unwrap().issue()).unwrap();
    let again = credentials
        .signed_in("dev", "files", &flow, issued, None)
        .await
        .unwrap();
    assert_eq!(again.id, id);
    assert_eq!(flow.definition, definition);
    assert!(crate::credentials::signed_out(&again).is_none());
    assert_eq!(
        credentials
            .access(&reach, "dev", id, &mcp(&mock), None)
            .await
            .unwrap()
            .token(),
        Some("access-2".to_owned())
    );
    // `POST /credentials` can't make one.
    let refused = credentials
        .create(
            "dev",
            sloppod_protocol::api::NewCredential {
                kind: "oauth".into(),
                name: "x".into(),
                config: Default::default(),
                secret: "x".into(),
            },
        )
        .await
        .unwrap();
    assert!(refused.is_err());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_token_is_checked_against_the_server_on_the_row_it_comes_from(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock::default()).await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 3600).await;
    // What the proxy read before the owner signed in again, the definition now at another server.
    let stale = credentials.oauth("dev", id).await.unwrap().unwrap();
    let flow = Flow {
        resource: "https://elsewhere.example/mcp".into(),
        ..crate::credentials::oauth_flow(&stale).unwrap()
    };
    let issued: Issued = serde_json::from_value(mock.lock().unwrap().issue()).unwrap();
    let again = credentials
        .signed_in("dev", "files", &flow, issued, None)
        .await
        .unwrap();
    assert_eq!(again.id, id);
    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/servers/files")
        .body(())
        .unwrap();
    let (parts, ()) = request.into_parts();
    let reach = reach();
    let url = mcp(&mock);
    let body = Bytes::new();
    let response = crate::definitions::signed_in(
        crate::definitions::Outgoing {
            reach: &reach,
            credentials: &credentials,
            identity: &[],
            parts: &parts,
            url: &url,
            body: &body,
        },
        "files",
        &stale,
        &url,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(mock.lock().unwrap().seen.is_empty());
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &url, None)
            .await
            .unwrap(),
        Access::Lapsed(_)
    ));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_401_to_a_replaced_token_doesn_t_sign_the_new_one_out(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock::default()).await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 3600).await;
    let reach = reach();
    let Access::Token(old) = credentials
        .access(&reach, "dev", id, &mcp(&mock), None)
        .await
        .unwrap()
    else {
        panic!("no token");
    };
    // Signed in again, and the new authorization server happens to issue the same string.
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    let flow = crate::credentials::oauth_flow(&row).unwrap();
    let issued: Issued = serde_json::from_value(
        json!({"access_token": old.token, "token_type": "Bearer", "expires_in": 3600}),
    )
    .unwrap();
    credentials
        .signed_in("dev", "files", &flow, issued, None)
        .await
        .unwrap();
    let why = "the server refused a token just refreshed";
    assert_eq!(
        credentials
            .sign_out_refused(id, old.generation, why)
            .await
            .unwrap(),
        Refusal::Replaced
    );
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    assert!(crate::credentials::signed_out(&row).is_none());
    let Access::Token(new) = credentials
        .access(&reach, "dev", id, &mcp(&mock), None)
        .await
        .unwrap()
    else {
        panic!("no token");
    };
    assert_eq!(new.token, old.token);
    assert_eq!(
        credentials
            .sign_out_refused(id, new.generation, why)
            .await
            .unwrap(),
        Refusal::Lapsed
    );
    let row = credentials.oauth("dev", id).await.unwrap().unwrap();
    assert!(crate::credentials::signed_out(&row).is_some());
    // Lapsed already, it stays so.
    assert_eq!(
        credentials
            .sign_out_refused(id, old.generation, why)
            .await
            .unwrap(),
        Refusal::Lapsed
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_refreshed_token_that_has_expired_already_is_never_attached(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let mock = serve(Mock {
        refresh_expires_in: Some(0),
        ..Default::default()
    })
    .await;
    let (_, id) = signed_in_to(&db, &credentials, &mock, 30).await;
    let reach = reach();
    let url = mcp(&mock);
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &url, None)
            .await
            .unwrap(),
        Access::Transient(_)
    ));
    // The rotated refresh token was kept: the next refresh spends it, and that one's expired too.
    assert!(mock.lock().unwrap().good_refresh.contains("refresh-2"));
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &url, None)
            .await
            .unwrap(),
        Access::Transient(_)
    ));
    assert_eq!(mock.lock().unwrap().refreshes, 2);
    assert!(mock.lock().unwrap().good_refresh.contains("refresh-3"));
    // Nor after a refusal: the stored token has expired, so it's refreshed rather than sent.
    let refused = Some(uuid::Uuid::now_v7());
    assert!(matches!(
        credentials
            .access(&reach, "dev", id, &url, refused)
            .await
            .unwrap(),
        Access::Transient(_)
    ));
    assert_eq!(mock.lock().unwrap().refreshes, 3);
}

/// The access token an `Access` gives, if it gives one.
trait TokenOf {
    fn token(self) -> Option<String>;
}

impl TokenOf for Access {
    fn token(self) -> Option<String> {
        match self {
            Access::Token(bearer) => Some(bearer.token),
            _ => None,
        }
    }
}
