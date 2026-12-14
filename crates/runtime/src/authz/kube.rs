//! Requests on a session's kube listener (ADR 11, 2026-12-10): allowed while one of its live `kube` grants covers the
//! whole request, sent on with a token for the session's ServiceAccount in place of whatever the pod sent, and refused
//! outright while any of its access is being taken away. RBAC is only the outer bound: the session's bindings are the
//! union of its grants, so the decision is made here, grant by grant.

use std::collections::BTreeMap;

use sloppod_base::kube_access::{self, KubeAccess, Request};
use sloppod_contracts::Decision;
use sloppod_db::kube::KubeState;

use super::telemetry::Verdict;
use crate::{AppState, db};

/// Why a request is refused, as the agent reads it.
#[derive(Debug, PartialEq)]
pub struct Refused {
    pub status: u16,
    pub message: String,
}

fn refused(status: u16, message: impl Into<String>) -> Refused {
    Refused {
        status,
        message: format!("sloppod: {}\n", message.into()),
    }
}

/// Whether the session's request may go out, from what's recorded of its access now and its levels' rules as last read.
/// `now` is the request's time, so an expiry takes effect without waiting for anything to notice it.
pub fn judge(
    state: &KubeState,
    access: &KubeAccess,
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), Refused> {
    // The session's identity may impersonate in its namespace under `write`, which RBAC would judge apart from the
    // request this sees.
    if headers.keys().any(|name| name.starts_with("impersonate-")) {
        return Err(refused(
            403,
            "impersonation isn't allowed through sloppod's kube listener; send the request as the session itself.",
        ));
    }
    if state.teardown {
        return Err(refused(
            503,
            "this session's Kubernetes access is being changed, and new requests are refused meanwhile; streams already \
             open run on until their time limit. Try again in a few seconds.",
        ));
    }
    // Each with the rules it was approved under, as read once: the same snapshot judges the request below.
    let live: Vec<(&sloppod_db::kube::KubeGrant, kube_access::LevelRules)> = state
        .grants
        .iter()
        .filter(|g| g.expires_at.is_none_or(|at| at > now))
        .filter_map(|g| access.approved_rules(&g.params).map(|rules| (g, rules)))
        .collect();
    // A binding left for a grant that ran out, was revoked or narrowed, or whose level changed: its RBAC still holds
    // until it's deleted, so nothing goes out meanwhile.
    let stale = state.bindings.iter().any(|binding| {
        !live.iter().any(|(g, _)| {
            g.id == binding.grant_id && kube_access::params_hash(&g.params) == binding.params_hash
        })
    });
    if stale {
        return Err(refused(
            503,
            "some of this session's Kubernetes access was just taken away (revoked, run out, or its level changed), \
             and it isn't all gone yet. Try again in a few seconds; `list_grants` shows what's left.",
        ));
    }
    if live.is_empty() {
        return Err(refused(
            403,
            "this session has no Kubernetes access. Ask for it with `request_grant` (capability `kube`); \
             `list_grants` says which levels and namespaces can be granted.",
        ));
    }
    match kube_access::parse(method, path) {
        Request::Discovery => Ok(()),
        Request::Other => Err(refused(
            403,
            format!(
                "no Kubernetes grant reaches {method} {path}: only the API's resources and discovery do."
            ),
        )),
        Request::Resource(request) => {
            let covered = live.iter().any(|(grant, rules)| {
                kube_access::grant_covers(&grant.params, &rules.rules, &request)
            });
            if covered {
                Ok(())
            } else {
                Err(refused(
                    403,
                    format!(
                        "none of this session's Kubernetes grants allows {} on its own. Ask for one that does with \
                         `request_grant` (capability `kube`), with `rules` for just this if a whole level is more than \
                         it needs.",
                        request.describe()
                    ),
                ))
            }
        }
    }
}

/// What a request on the session's kube listener gets.
pub async fn decide(
    state: &AppState,
    session: &db::SessionRow,
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
) -> (Decision, Verdict) {
    let deny = |refusal: Refused, verdict| {
        (
            Decision::Deny {
                status: refusal.status,
                message: refusal.message,
                content_type: None,
                expected: false,
            },
            verdict,
        )
    };
    let recorded = match sloppod_db::kube::state(&state.db, session.id).await {
        Ok(recorded) => recorded,
        Err(e) => {
            tracing::error!(session = %session.id, error = %e, "reading a session's Kubernetes access");
            return deny(
                refused(
                    503,
                    "couldn't read this session's Kubernetes access; try again.",
                ),
                Verdict::Error,
            );
        }
    };
    if let Err(refusal) = judge(
        &recorded,
        &state.kube_access,
        method,
        path,
        headers,
        chrono::Utc::now(),
    ) {
        tracing::info!(session = %session.id, method, path, status = refusal.status, "kube request refused");
        return deny(refusal, Verdict::Deny);
    }
    let token = match state
        .kube_access
        .token(&session.id.to_string(), recorded.identity)
        .await
    {
        Ok(token) => token,
        Err(e) => {
            tracing::error!(session = %session.id, error = %format!("{e:#}"), "minting a token for a session's Kubernetes access");
            return deny(
                refused(
                    503,
                    "couldn't get a token for this session's Kubernetes identity; try again.",
                ),
                Verdict::Error,
            );
        }
    };
    tracing::info!(session = %session.id, method, path, "kube request");
    (
        Decision::Allow {
            set_headers: vec![("authorization".to_owned(), format!("Bearer {token}"))],
            remove_headers: Vec::new(),
        },
        Verdict::Allow,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sloppod_base::kube_access::{Settings, params_hash};
    use sloppod_db::kube::{KubeBinding, KubeGrant};
    use uuid::Uuid;

    fn access() -> std::sync::Arc<KubeAccess> {
        access_in(&["app"])
    }

    fn access_in(namespaces: &[&str]) -> std::sync::Arc<KubeAccess> {
        let access = KubeAccess::new(
            Settings {
                levels: vec![("read".into(), "r".into()), ("write".into(), "w".into())],
                namespaces: namespaces.iter().map(|ns| ns.to_string()).collect(),
                ..Default::default()
            },
            None,
        );
        access.set_level(
            "read",
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods", "pods/log"], "verbs": ["get", "list", "watch"]}]})),
        );
        access.set_level(
            "write",
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods", "pods/exec"], "verbs": ["get", "create", "delete"]}]})),
        );
        access
    }

    fn grant(access: &KubeAccess, level: &str, extra: serde_json::Value) -> KubeGrant {
        let Some(Ok(rules)) = access.level(level) else {
            panic!()
        };
        let mut params = json!({"level": level, "cluster_role": access.settings.cluster_role(level), "rules_hash": rules.hash, "namespaces": ["app"]});
        if let Some(extra) = extra.as_object() {
            for (k, v) in extra {
                params[k] = v.clone();
            }
        }
        KubeGrant {
            id: Uuid::now_v7(),
            params,
            expires_at: None,
        }
    }

    fn bound(grant: &KubeGrant) -> KubeBinding {
        KubeBinding {
            grant_id: grant.id,
            kind: "RoleBinding".into(),
            namespace: "app".into(),
            name: format!("sloppod-kube-{}", grant.id),
            params_hash: params_hash(&grant.params),
        }
    }

    fn check(
        state: &KubeState,
        access: &KubeAccess,
        method: &str,
        path: &str,
    ) -> Result<(), Refused> {
        judge(
            state,
            access,
            method,
            path,
            &BTreeMap::new(),
            chrono::Utc::now(),
        )
    }

    #[test]
    fn a_request_goes_out_only_when_one_live_grant_covers_it() {
        let access = access();
        let read = grant(&access, "read", json!({}));
        let state = KubeState {
            bindings: vec![bound(&read)],
            grants: vec![read],
            teardown: false,
            identity: None,
        };
        assert_eq!(
            check(&state, &access, "GET", "/api/v1/namespaces/app/pods"),
            Ok(())
        );
        assert_eq!(check(&state, &access, "GET", "/apis"), Ok(()));
        let exec = check(
            &state,
            &access,
            "POST",
            "/api/v1/namespaces/app/pods/web/exec?command=sh",
        )
        .unwrap_err();
        assert_eq!(exec.status, 403);
        assert!(
            exec.message.contains("`create` on `pods/exec`"),
            "{}",
            exec.message
        );
        // A denied namespace.
        assert_eq!(
            check(
                &state,
                &access,
                "GET",
                "/api/v1/namespaces/kube-system/pods"
            )
            .unwrap_err()
            .status,
            403
        );
        assert_eq!(
            check(&state, &access, "GET", "/healthz")
                .unwrap_err()
                .status,
            403
        );
    }

    #[test]
    fn a_narrow_grant_doesn_t_borrow_another_s_level() {
        let access = access();
        let read = grant(&access, "read", json!({}));
        let narrow = grant(
            &access,
            "write",
            json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["delete"], "resourceNames": ["web"]}]}),
        );
        let state = KubeState {
            bindings: vec![bound(&read), bound(&narrow)],
            grants: vec![read, narrow],
            teardown: false,
            identity: None,
        };
        assert_eq!(
            check(&state, &access, "DELETE", "/api/v1/namespaces/app/pods/web"),
            Ok(())
        );
        assert!(check(&state, &access, "DELETE", "/api/v1/namespaces/app/pods/api").is_err());
        assert!(
            check(
                &state,
                &access,
                "POST",
                "/api/v1/namespaces/app/pods/web/exec"
            )
            .is_err()
        );
    }

    #[test]
    fn access_being_taken_away_refuses_everything() {
        let access = access();
        let read = grant(&access, "read", json!({}));
        let mut expired = grant(&access, "write", json!({}));
        expired.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
        // Its binding is still recorded: nothing goes out, not even what the live grant allows.
        let state = KubeState {
            bindings: vec![bound(&read), bound(&expired)],
            grants: vec![read.clone(), expired],
            teardown: false,
            identity: None,
        };
        assert_eq!(
            check(&state, &access, "GET", "/api/v1/namespaces/app/pods")
                .unwrap_err()
                .status,
            503
        );
        // Revoked: its row is gone, its binding isn't.
        let revoked = grant(&access, "write", json!({}));
        let state = KubeState {
            bindings: vec![bound(&read), bound(&revoked)],
            grants: vec![read.clone()],
            teardown: false,
            identity: None,
        };
        assert_eq!(
            check(&state, &access, "GET", "/api/v1/namespaces/app/pods")
                .unwrap_err()
                .status,
            503
        );
        // A teardown under way.
        let state = KubeState {
            bindings: vec![bound(&read)],
            grants: vec![read.clone()],
            teardown: true,
            identity: None,
        };
        assert_eq!(
            check(&state, &access, "GET", "/api/v1/namespaces/app/pods")
                .unwrap_err()
                .status,
            503
        );
        // The level's rules changed since approval: suspended.
        let state = KubeState {
            bindings: vec![bound(&read)],
            grants: vec![read],
            teardown: false,
            identity: None,
        };
        access.set_level("read", Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods", "secrets"], "verbs": ["get"]}]})));
        assert_eq!(
            check(&state, &access, "GET", "/api/v1/namespaces/app/pods")
                .unwrap_err()
                .status,
            503
        );
    }

    #[test]
    fn a_namespace_the_deployment_stopped_offering_suspends_its_grants() {
        let read = grant(&access(), "read", json!({}));
        let state = KubeState {
            bindings: vec![bound(&read)],
            grants: vec![read],
            teardown: false,
            identity: None,
        };
        let withdrawn = access_in(&["other"]);
        assert_eq!(
            check(&state, &withdrawn, "GET", "/api/v1/namespaces/app/pods")
                .unwrap_err()
                .status,
            503
        );
    }

    #[test]
    fn impersonation_and_no_access_are_refused() {
        let access = access();
        let read = grant(&access, "read", json!({}));
        let state = KubeState {
            bindings: vec![bound(&read)],
            grants: vec![read],
            teardown: false,
            identity: None,
        };
        let headers = BTreeMap::from([("impersonate-user".to_owned(), "system:admin".to_owned())]);
        assert_eq!(
            judge(
                &state,
                &access,
                "GET",
                "/api/v1/namespaces/app/pods",
                &headers,
                chrono::Utc::now()
            )
            .unwrap_err()
            .status,
            403
        );
        let none = KubeState {
            bindings: vec![],
            grants: vec![],
            teardown: false,
            identity: None,
        };
        assert!(
            check(&none, &access, "GET", "/api")
                .unwrap_err()
                .message
                .contains("request_grant")
        );
    }
}
