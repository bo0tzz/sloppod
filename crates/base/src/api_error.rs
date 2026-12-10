//! The errors the runtime answers with (`docs/api.md`), the same on each surface: the REST API answers
//! `{"error": {"code", "message"}}` with the kind's status, ACP and MCP a JSON-RPC error with the kind's code and its
//! name in `data.code`, and MCP's tools a short message with `isError`. What went wrong inside the runtime (a
//! database, Kubernetes or GitHub failure) is logged, and the caller only hears that it failed.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// What kind of failure an error is, which decides how each surface reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The request is malformed or asks for something that doesn't apply.
    Invalid,
    /// The caller isn't signed in.
    Unauthenticated,
    /// The caller may not do this.
    Forbidden,
    /// What the request names doesn't exist, or isn't the caller's.
    NotFound,
    /// The request clashes with the state it acts on, e.g. a proposal that was already decided.
    Conflict,
    /// What the request names was taken back for good, e.g. a retracted shown file.
    Gone,
    /// What the request names can't be served the way it asks, e.g. a shown file that isn't a raster image, inline.
    UnsupportedType,
    /// What the request acts on can't take it now, e.g. a session whose agent isn't running yet; it may later.
    Unavailable,
    /// Something the runtime depends on (GitHub, the identity provider, a linked server) failed or refused.
    Upstream,
    /// The runtime failed.
    Internal,
}

impl ErrorKind {
    pub const ALL: [ErrorKind; 10] = [
        ErrorKind::Invalid,
        ErrorKind::Unauthenticated,
        ErrorKind::Forbidden,
        ErrorKind::NotFound,
        ErrorKind::Conflict,
        ErrorKind::Gone,
        ErrorKind::UnsupportedType,
        ErrorKind::Unavailable,
        ErrorKind::Upstream,
        ErrorKind::Internal,
    ];

    /// The name clients match on: `error.code` on the REST API, `error.data.code` on JSON-RPC.
    pub fn code(self) -> &'static str {
        match self {
            ErrorKind::Invalid => "invalid",
            ErrorKind::Unauthenticated => "unauthenticated",
            ErrorKind::Forbidden => "forbidden",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Conflict => "conflict",
            ErrorKind::Gone => "gone",
            ErrorKind::UnsupportedType => "unsupported_type",
            ErrorKind::Unavailable => "unavailable",
            ErrorKind::Upstream => "upstream",
            ErrorKind::Internal => "internal",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            ErrorKind::Invalid => StatusCode::BAD_REQUEST,
            ErrorKind::Unauthenticated => StatusCode::UNAUTHORIZED,
            ErrorKind::Forbidden => StatusCode::FORBIDDEN,
            ErrorKind::NotFound => StatusCode::NOT_FOUND,
            ErrorKind::Conflict => StatusCode::CONFLICT,
            ErrorKind::Gone => StatusCode::GONE,
            ErrorKind::UnsupportedType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorKind::Upstream => StatusCode::BAD_GATEWAY,
            ErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The kind a status says, for a refusal made as a status: one of ours, else invalid or internal by its class.
    pub fn of_status(status: StatusCode) -> ErrorKind {
        Self::ALL
            .into_iter()
            .find(|kind| kind.status() == status)
            .unwrap_or(if status.is_server_error() {
                ErrorKind::Internal
            } else {
                ErrorKind::Invalid
            })
    }

    /// The JSON-RPC error code: JSON-RPC's own for invalid params and internal errors, ACP's for authentication
    /// required (-32000) and a resource not found (-32002), and codes of sloppod's in the server range for the rest.
    pub fn rpc_code(self) -> i64 {
        match self {
            ErrorKind::Invalid => -32602,
            ErrorKind::Unauthenticated => -32000,
            ErrorKind::NotFound => -32002,
            ErrorKind::Forbidden => -32003,
            ErrorKind::Conflict => -32004,
            ErrorKind::Gone => -32007,
            ErrorKind::UnsupportedType => -32008,
            ErrorKind::Upstream => -32005,
            ErrorKind::Unavailable => -32006,
            ErrorKind::Internal => -32603,
        }
    }
}

/// What the caller hears of an internal failure; the failure itself is logged.
pub const INTERNAL_MESSAGE: &str = "an internal error; the runtime logged it";

#[derive(Debug)]
pub struct ApiError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ApiError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        ApiError {
            kind,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Invalid, message)
    }

    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unauthenticated, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Forbidden, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unavailable, message)
    }

    /// A failure of something the runtime depends on, in words fit for the caller: what failed, not its internals.
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Upstream, message)
    }

    /// The runtime's own failure: logged with its detail, answered without it.
    pub fn internal(error: impl std::fmt::Debug) -> Self {
        tracing::error!(error = ?error, "request failed");
        Self::new(ErrorKind::Internal, INTERNAL_MESSAGE)
    }

    pub fn status(&self) -> StatusCode {
        self.kind.status()
    }

    /// The REST body.
    pub fn body(&self) -> Value {
        json!({"error": {"code": self.kind.code(), "message": self.message}})
    }

    /// The `error` member of a JSON-RPC response.
    pub fn rpc(&self) -> Value {
        json!({
            "code": self.kind.rpc_code(),
            "message": self.message,
            "data": {"code": self.kind.code()},
        })
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status(), Json(self.body())).into_response()
    }
}

impl std::error::Error for ApiError {}

/// An `ApiError` carried through `anyhow` (`ApiError::invalid(..).into()`) comes out as it went in; any other error is
/// internal.
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        e.downcast::<ApiError>().unwrap_or_else(ApiError::internal)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        ApiError::internal(e)
    }
}

impl From<kube::Error> for ApiError {
    fn from(e: kube::Error) -> Self {
        ApiError::internal(e)
    }
}

/// Gives the API's answers that axum made rather than a handler (an extractor's rejection of a body that isn't JSON or
/// a path that isn't a UUID, a method a route doesn't take) the typed shape, as `map_response` on the API's router.
pub async fn typed_rejections(response: Response) -> Response {
    let status = response.status();
    let json = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if json || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&body).trim().to_owned();
    let kind = ErrorKind::of_status(status);
    if kind == ErrorKind::Internal {
        return ApiError::internal(text).into_response();
    }
    let message = match text.is_empty() {
        true => status.canonical_reason().unwrap_or("error").to_lowercase(),
        false => text,
    };
    ApiError::new(kind, message).into_response()
}

/// What an agent's tool call (MCP) hears of a failure, answered with `isError` like its other refusals: an `ApiError`'s
/// message, and for the runtime's own failure, which is logged, only that it failed.
pub fn failure_message(error: impl Into<ApiError>) -> String {
    error.into().message
}

pub fn not_found() -> ApiError {
    ApiError::not_found("not found")
}

pub fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::invalid(message)
}

pub fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::conflict(message)
}

pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_maps_to_its_status_and_codes() {
        let expected = [
            (ErrorKind::Invalid, 400, "invalid", -32602),
            (ErrorKind::Unauthenticated, 401, "unauthenticated", -32000),
            (ErrorKind::Forbidden, 403, "forbidden", -32003),
            (ErrorKind::NotFound, 404, "not_found", -32002),
            (ErrorKind::Conflict, 409, "conflict", -32004),
            (ErrorKind::Gone, 410, "gone", -32007),
            (ErrorKind::UnsupportedType, 415, "unsupported_type", -32008),
            (ErrorKind::Unavailable, 503, "unavailable", -32006),
            (ErrorKind::Upstream, 502, "upstream", -32005),
            (ErrorKind::Internal, 500, "internal", -32603),
        ];
        assert_eq!(expected.len(), ErrorKind::ALL.len());
        for (kind, status, code, rpc) in expected {
            assert_eq!(kind.status().as_u16(), status, "{kind:?}");
            assert_eq!(kind.code(), code, "{kind:?}");
            assert_eq!(kind.rpc_code(), rpc, "{kind:?}");
        }
        let rpc_codes: std::collections::HashSet<_> =
            ErrorKind::ALL.iter().map(|k| k.rpc_code()).collect();
        assert_eq!(
            rpc_codes.len(),
            ErrorKind::ALL.len(),
            "each kind has its own JSON-RPC code"
        );
    }

    #[tokio::test]
    async fn an_error_answers_its_status_and_body() {
        for kind in ErrorKind::ALL {
            let response = ApiError::new(kind, "what happened").into_response();
            assert_eq!(response.status(), kind.status());
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body,
                json!({"error": {"code": kind.code(), "message": "what happened"}})
            );
        }
    }

    #[test]
    fn a_json_rpc_error_carries_the_kind() {
        let error = ApiError::conflict("already decided").rpc();
        assert_eq!(
            error,
            json!({"code": -32004, "message": "already decided", "data": {"code": "conflict"}})
        );
    }

    #[tokio::test]
    async fn an_extractors_rejection_has_the_typed_shape() {
        use axum::Router;
        use axum::extract::Path;
        use axum::routing::post;

        #[derive(serde::Deserialize)]
        struct Body {
            #[allow(dead_code)]
            url: String,
        }
        let app = Router::new()
            .route("/image-link", post(|_: Json<Body>| async { "ok" }))
            .route(
                "/sessions/{id}",
                post(|Path(_): Path<uuid::Uuid>| async { "ok" }),
            )
            .route(
                "/decided",
                post(|| async { ApiError::conflict("the proposal was already decided") }),
            )
            .layer(axum::middleware::map_response(typed_rejections));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();
        let answer = |request: reqwest::RequestBuilder| async move {
            let response = request.send().await.unwrap();
            (
                response.status().as_u16(),
                response.json::<Value>().await.unwrap(),
            )
        };

        let (status, body) = answer(
            client
                .post(format!("{at}/image-link"))
                .header("content-type", "application/json")
                .body("{not json"),
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "invalid", "{body}");
        assert!(!body["error"]["message"].as_str().unwrap().is_empty());
        // A missing field is axum's 422; it's the request's fault, so invalid.
        let (status, body) = answer(
            client
                .post(format!("{at}/image-link"))
                .header("content-type", "application/json")
                .body("{}"),
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "invalid", "{body}");
        assert!(
            body["error"]["message"].as_str().unwrap().contains("url"),
            "{body}"
        );
        let (status, body) = answer(client.post(format!("{at}/sessions/not-a-uuid"))).await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "invalid", "{body}");
        // A handler's own error passes as it is.
        let (status, body) = answer(client.post(format!("{at}/decided"))).await;
        assert_eq!(status, 409);
        assert_eq!(
            body,
            json!({"error": {"code": "conflict", "message": "the proposal was already decided"}})
        );
    }

    #[test]
    fn an_error_carried_through_anyhow_keeps_its_kind() {
        let carried: anyhow::Error = ApiError::conflict("the run has stopped already").into();
        let error = ApiError::from(carried.context("starting the run"));
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert_eq!(error.message, "the run has stopped already");
        // A tool call hears the same.
        let carried: anyhow::Error = ApiError::invalid("nothing new").into();
        assert_eq!(failure_message(carried), "nothing new");
        assert_eq!(
            failure_message(anyhow::anyhow!("pool timed out")),
            INTERNAL_MESSAGE
        );
    }

    #[tokio::test]
    async fn an_internal_error_keeps_its_detail_out_of_the_answer() {
        let detail = "error returned from database: relation \"sessions\" does not exist";
        let errors = [
            ApiError::from(anyhow::anyhow!(detail)),
            ApiError::from(sqlx::Error::Protocol(detail.into())),
            ApiError::internal(detail),
        ];
        for error in errors {
            assert_eq!(error.kind, ErrorKind::Internal);
            assert!(!error.rpc().to_string().contains("sessions"));
            let response = error.into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(!body.contains("sessions"), "{body}");
            assert!(body.contains(INTERNAL_MESSAGE), "{body}");
        }
    }
}
