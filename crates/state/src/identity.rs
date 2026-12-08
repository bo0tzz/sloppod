//! Which session a request on the sessions port comes from: its pod's ServiceAccount token, which the supervisor
//! attaches (#196), verified by the Kubernetes API like the supervisor link's. A request without one isn't a
//! session's: its IP says nothing about which session sent it.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use axum::http::{HeaderMap, header};
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, PostParams};
use sloppod_base::pods::SESSION_LABEL;
use uuid::Uuid;

use crate::AppState;

/// How long a verified token is trusted without asking the API again. Tokens live an hour or more, and every agent
/// request would otherwise cost a TokenReview.
const TRUST_FOR: Duration = Duration::from_secs(60);

static VERIFIED: LazyLock<Mutex<HashMap<String, (Uuid, Instant)>>> =
    LazyLock::new(Default::default);

/// The calling session, or `None` if the caller isn't one.
pub async fn calling_session(state: &AppState, headers: &HeaderMap) -> Option<Uuid> {
    let Some(token) = pod_token(headers) else {
        tracing::warn!("a request on the sessions port without a pod's token");
        return None;
    };
    if let Some(session) = cached(token) {
        return Some(session);
    }
    match authenticate(state, token).await {
        Ok(session) => {
            let mut verified = VERIFIED.lock().unwrap();
            verified.retain(|_, (_, at)| at.elapsed() < TRUST_FOR);
            verified.insert(token.to_owned(), (session, Instant::now()));
            Some(session)
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "a session token that doesn't check out");
            None
        }
    }
}

/// The pod token a request carries, if any. The placeholder an agent's memini client sends as its own key isn't one: the
/// supervisor replaces it, so a request still carrying it didn't come through the supervisor, and isn't worth a TokenReview.
fn pod_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| *token != crate::adapter::PLACEHOLDER)
}

fn cached(token: &str) -> Option<Uuid> {
    let verified = VERIFIED.lock().unwrap();
    verified
        .get(token)
        .filter(|(_, at)| at.elapsed() < TRUST_FOR)
        .map(|(session, _)| *session)
}

/// The session whose pod a ServiceAccount token was issued to, checked by the Kubernetes API.
pub async fn authenticate(state: &AppState, token: &str) -> anyhow::Result<Uuid> {
    let review = TokenReview {
        spec: TokenReviewSpec {
            token: Some(token.to_owned()),
            audiences: Some(vec!["sloppod".into()]),
        },
        ..Default::default()
    };
    let review = Api::<TokenReview>::all(state.kube.clone())
        .create(&PostParams::default(), &review)
        .await?;
    let status = review.status.context("token review without status")?;
    if status.authenticated != Some(true) {
        bail!(
            "token not authenticated: {}",
            status.error.unwrap_or_default()
        );
    }
    let user = status.user.context("token review without user")?;
    let expected = format!(
        "system:serviceaccount:{}:{}",
        state.config.namespace, state.config.session_service_account
    );
    if user.username.as_deref() != Some(expected.as_str()) {
        bail!("unexpected identity {:?}", user.username);
    }
    let pod = user
        .extra
        .as_ref()
        .and_then(|e| e.get("authentication.kubernetes.io/pod-name"))
        .and_then(|v| v.first())
        .context("token is not bound to a pod")?;
    if let Some(session) = state.pods.session_for_pod(pod) {
        return Ok(session);
    }
    let pod = Api::<Pod>::namespaced(state.kube.clone(), &state.config.namespace)
        .get(pod)
        .await?;
    pod.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(SESSION_LABEL))
        .and_then(|s| s.parse().ok())
        .context("pod is not a session pod")
}
#[cfg(test)]
mod tests {
    use super::*;

    fn with_auth(value: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn only_a_real_bearer_token_is_a_pod_token() {
        // No token, or the memini client's placeholder: not a session's request.
        assert_eq!(pod_token(&with_auth(None)), None);
        let placeholder = format!("Bearer {}", crate::adapter::PLACEHOLDER);
        assert_eq!(pod_token(&with_auth(Some(&placeholder))), None);
        // Anything else is checked as a pod token, and refused if it isn't one.
        assert_eq!(
            pod_token(&with_auth(Some("Bearer eyJ.pod.token"))),
            Some("eyJ.pod.token")
        );
        assert_eq!(
            pod_token(&with_auth(Some("Bearer not-a-token"))),
            Some("not-a-token")
        );
        assert_eq!(pod_token(&with_auth(Some("Basic abc"))), None);
    }
}
