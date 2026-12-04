//! The per-request authorizer: Envoy's `ext_authz` gRPC API (ADR 11).

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use envoy_types::ext_authz::v3::pb::{
    Authorization, AuthorizationServer, CheckRequest, CheckResponse, HeaderAppendAction,
    HttpStatusCode,
};
use envoy_types::ext_authz::v3::{
    CheckResponseExt, DeniedHttpResponseBuilder, OkHttpResponseBuilder,
};
use sloppod_contracts::{Decision, HttpRequest, header_ops};
use tonic::{Request, Response, Status};

use crate::{AppState, db, sent_links};

pub struct Authorizer {
    state: AppState,
}

pub async fn serve(addr: SocketAddr, state: AppState) -> anyhow::Result<()> {
    tonic::transport::Server::builder()
        .add_service(AuthorizationServer::new(Authorizer { state }))
        .serve(addr)
        .await?;
    Ok(())
}

fn deny(message: &str) -> CheckResponse {
    deny_with(403, message, None)
}

fn deny_with(status: u16, message: &str, content_type: Option<&str>) -> CheckResponse {
    let code = match status {
        200 => HttpStatusCode::Ok,
        401 => HttpStatusCode::Unauthorized,
        404 => HttpStatusCode::NotFound,
        429 => HttpStatusCode::TooManyRequests,
        503 => HttpStatusCode::ServiceUnavailable,
        _ => HttpStatusCode::Forbidden,
    };
    let mut denied = DeniedHttpResponseBuilder::new();
    denied
        .set_http_status(code)
        .add_header(
            "content-type",
            content_type.unwrap_or("text/plain; charset=utf-8"),
            None,
            false,
        )
        .set_body(message);
    let mut response = CheckResponse::with_status(Status::permission_denied(message.trim()));
    response.set_http_response(denied);
    response
}

impl Authorizer {
    async fn decide(&self, check: CheckRequest) -> CheckResponse {
        // Which session's listener the request came through, stamped by the listener itself (#196); Cilium chooses
        // the listener from the session's own policy, so the pod can't name another.
        let session_id = check
            .attributes
            .as_ref()
            .and_then(|a| a.context_extensions.get("session"))
            .and_then(|s| s.parse::<uuid::Uuid>().ok());
        let Some(http) = check
            .attributes
            .as_ref()
            .and_then(|a| a.request.as_ref())
            .and_then(|r| r.http.as_ref())
        else {
            return deny("sloppod: not an HTTP request.\n");
        };
        let host = http
            .host
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(session_id) = session_id else {
            tracing::warn!(%host, "request through a listener that names no session");
            return deny("sloppod: request through a listener that names no session.\n");
        };
        let session = match db::get_session(&self.state.db, session_id).await {
            Ok(Some(session)) => match session.not_acting() {
                None => session,
                Some(why) => {
                    tracing::warn!(session = %session_id, %host, why, "request from a session that can't act");
                    return deny(&format!(
                        "sloppod: this session is {why}, so nothing goes out in its name.\n"
                    ));
                }
            },
            Ok(None) => return deny("sloppod: unknown session.\n"),
            // Ours, not the request's: say so, so the agent tries again rather than giving up.
            Err(e) => {
                tracing::error!(session = %session_id, %host, error = %e, "loading the session to authorize a request");
                return deny_with(
                    503,
                    "sloppod: couldn't load the session; try again.\n",
                    None,
                );
            }
        };
        let headers: BTreeMap<String, String> = http
            .headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let body_truncated = headers
            .get("x-envoy-auth-partial-body")
            .is_some_and(|v| v == "true");
        let body = if http.raw_body.is_empty() {
            http.body.clone().into_bytes()
        } else {
            http.raw_body.clone()
        };
        let request = HttpRequest {
            method: http.method.clone(),
            host: host.clone(),
            path: http.path.clone(),
            headers,
            body,
            body_truncated,
        };
        let context = session.context();
        // A link the user sent is fetched as sent (#507), unless the session reaches its host through a policy anyway.
        let held = self.state.policies.hosts_for(&context).contains(&host);
        let links = if held {
            Ok(Vec::new())
        } else {
            db::live_links(&self.state.db, session_id, &host).await
        };
        let links = match links {
            Ok(targets) => targets
                .into_iter()
                .map(|target| sent_links::Link {
                    host: host.clone(),
                    target,
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                tracing::error!(session = %session_id, %host, error = %e, "loading the links the user sent");
                return deny_with(
                    503,
                    "sloppod: couldn't load the session's links; try again.\n",
                    None,
                );
            }
        };
        let decision = if let Some(decision) =
            sent_links::decide(&links, &request, destination(&check))
        {
            decision
        } else if let Some(policy) = self.state.policies.for_host(&host) {
            match policy.decide(&context, &request).await {
                Ok(decision) => decision,
                Err(e) => {
                    tracing::error!(session = %session_id, %host, error = %e, "request policy failed");
                    return deny_with(
                        503,
                        &format!("sloppod: the {host} policy failed: {e}\n"),
                        None,
                    );
                }
            }
        } else if !links.is_empty() {
            sent_links::refusal(&request)
        } else {
            return deny(&format!("sloppod: no request policy for {host}.\n"));
        };
        match decision {
            Decision::Allow {
                set_headers,
                remove_headers,
            } => {
                tracing::info!(session = %session_id, method = %request.method, %host, path = %request.path_only(), "allow");
                let (set_headers, remove_headers) = header_ops(set_headers, remove_headers);
                let mut ok = OkHttpResponseBuilder::new();
                for name in remove_headers {
                    ok.remove_header(name);
                }
                for (name, value) in set_headers {
                    ok.add_header(
                        name,
                        value,
                        Some(HeaderAppendAction::OverwriteIfExistsOrAdd),
                        false,
                    );
                }
                let mut response = CheckResponse::with_status(Status::ok("allowed"));
                response.set_http_response(ok);
                response
            }
            Decision::Deny {
                status,
                message,
                content_type,
            } => {
                tracing::info!(session = %session_id, method = %request.method, %host, path = %request.path_only(), status, "deny");
                deny_with(status, &message, content_type.as_deref())
            }
        }
    }
}

#[tonic::async_trait]
impl Authorization for Authorizer {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        Ok(Response::new(self.decide(request.into_inner()).await))
    }
}

/// The address the request was on its way to, as the listener saw the connection: the session's original
/// destination, which Cilium redirected to the listener.
fn destination(check: &CheckRequest) -> Option<IpAddr> {
    let address = check
        .attributes
        .as_ref()?
        .destination
        .as_ref()?
        .address
        .as_ref()?;
    match address.address.as_ref()? {
        envoy_types::pb::envoy::config::core::v3::address::Address::SocketAddress(socket) => {
            socket.address.parse().ok()
        }
        _ => None,
    }
}
