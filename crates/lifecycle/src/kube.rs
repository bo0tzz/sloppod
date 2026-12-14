//! Sessions' `kube` grants made real in RBAC (ADR 11, 2026-12-10): a ServiceAccount per session in sloppod's namespace,
//! and a RoleBinding (or ClusterRoleBinding) of each grant's level to it. Reconciled against the live grants under the
//! session's egress lock, at startup and on every grant change. Losing access tears the session's kube listener down
//! first, so streams already open stop, then deletes the bindings that no longer hold; the listener is written again
//! for the grants left as the egress lands.

use k8s_openapi::api::core::v1::ServiceAccount;
use k8s_openapi::api::rbac::v1::{ClusterRoleBinding, RoleBinding, RoleRef, Subject};
use kube::api::{Api, DeleteParams, ObjectMeta, PostParams};
use sloppod_base::kube_access::{self, KubeAccess, binding_name, params_hash, service_account};
use sloppod_db::kube::{self as records, KubeBinding};
use uuid::Uuid;

use crate::{AppState, db};

const ROLE_BINDING: &str = "RoleBinding";
const CLUSTER_ROLE_BINDING: &str = "ClusterRoleBinding";

/// The bindings a session's live grants call for: those still as approved (a grant whose level's rules changed is
/// suspended, and binds nothing until it's approved again).
pub fn desired(access: &KubeAccess, grants: &[records::KubeGrant]) -> Vec<(KubeBinding, String)> {
    let mut wanted = Vec::new();
    for grant in grants {
        if grant.expires_at.is_some_and(|at| at <= chrono::Utc::now())
            || !access.as_approved(&grant.params)
        {
            continue;
        }
        let role = grant.params["cluster_role"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let hash = params_hash(&grant.params);
        let binding = |kind: &str, namespace: &str| KubeBinding {
            grant_id: grant.id,
            kind: kind.to_owned(),
            namespace: namespace.to_owned(),
            name: binding_name(&grant.id),
            params_hash: hash.clone(),
        };
        match kube_access::bound_in(&grant.params) {
            Some(namespaces) => {
                for ns in namespaces {
                    wanted.push((binding(ROLE_BINDING, &ns), role.clone()));
                }
            }
            None => wanted.push((binding(CLUSTER_ROLE_BINDING, ""), role)),
        }
    }
    wanted
}

/// What a reconcile found and did.
pub struct Reconciled {
    /// The session holds a live grant with its bindings made: its kube listener should be there.
    pub live: bool,
    /// Its access was cut, so its listener was deleted and has to be written again.
    pub cut: bool,
}

/// Brings a session's ServiceAccount and bindings in line with its live grants. Run under its egress lock, before its
/// egress is applied. Bindings that no longer hold are deleted after its kube listener, with a teardown recorded until
/// [`finish`] clears it. Errors leave the records as they are, for the next try: the authorizer only refuses more.
pub async fn reconcile(state: &AppState, id: Uuid) -> anyhow::Result<Reconciled> {
    let session = id.to_string();
    let grants = records::live_grants(&state.db, id).await?;
    let wanted = desired(&state.kube_access, &grants);
    let recorded = records::bindings(&state.db, id).await?;
    let stale: Vec<&KubeBinding> = recorded
        .iter()
        .filter(|b| !wanted.iter().any(|(w, _)| w == *b))
        .collect();
    let tearing = records::in_teardown(&state.db, id).await?;
    let cut = !stale.is_empty() || tearing;
    if cut {
        records::start_teardown(&state.db, id).await?;
        // The listener first: deleting it is what stops a watch, exec or port-forward that's open.
        state
            .enforcer
            .cut_kube(&session)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        for binding in &stale {
            delete_binding(state, binding).await?;
            records::forget_binding(&state.db, binding).await?;
        }
    }
    let new: Vec<&(KubeBinding, String)> = wanted
        .iter()
        .filter(|(w, _)| !recorded.contains(w))
        .collect();
    if !new.is_empty() {
        ensure_service_account(state, &session).await?;
    }
    for (binding, role) in new {
        // Recorded before it's asked for: one whose creation didn't come back counts as made.
        records::record_binding(&state.db, id, binding).await?;
        create_binding(state, &session, binding, role).await?;
    }
    if wanted.is_empty() {
        let api: Api<ServiceAccount> = Api::namespaced(state.kube.clone(), &state.config.namespace);
        gone(
            api.delete(&service_account(&session), &DeleteParams::default())
                .await,
        )?;
        state.kube_access.forget_token(&session);
    }
    Ok(Reconciled {
        live: !wanted.is_empty(),
        cut,
    })
}

/// Clears a session's teardown once its listener is written again for the grants left, or isn't needed.
pub async fn finish(state: &AppState, id: Uuid) -> anyhow::Result<()> {
    records::end_teardown(&state.db, id).await?;
    Ok(())
}

/// For a session whose egress isn't applied now (parked, stopped): its bindings follow its grants all the same, and
/// with no listener to write again, a teardown ends once they do.
pub async fn reconcile_idle(state: &AppState, id: Uuid) -> anyhow::Result<()> {
    reconcile(state, id).await?;
    finish(state, id).await
}

async fn ensure_service_account(state: &AppState, session: &str) -> anyhow::Result<()> {
    let api: Api<ServiceAccount> = Api::namespaced(state.kube.clone(), &state.config.namespace);
    let account = ServiceAccount {
        metadata: ObjectMeta {
            name: Some(service_account(session)),
            labels: Some([("sloppod.dev/session".to_owned(), session.to_owned())].into()),
            ..Default::default()
        },
        automount_service_account_token: Some(false),
        ..Default::default()
    };
    exists_or_made(api.create(&PostParams::default(), &account).await)
}

fn labels(session: &str, binding: &KubeBinding) -> std::collections::BTreeMap<String, String> {
    [
        ("sloppod.dev/session".to_owned(), session.to_owned()),
        ("sloppod.dev/grant".to_owned(), binding.grant_id.to_string()),
    ]
    .into()
}

async fn create_binding(
    state: &AppState,
    session: &str,
    binding: &KubeBinding,
    role: &str,
) -> anyhow::Result<()> {
    let role_ref = RoleRef {
        api_group: "rbac.authorization.k8s.io".into(),
        kind: "ClusterRole".into(),
        name: role.to_owned(),
    };
    let subjects = Some(vec![Subject {
        kind: "ServiceAccount".into(),
        name: service_account(session),
        namespace: Some(state.config.namespace.clone()),
        ..Default::default()
    }]);
    let metadata = ObjectMeta {
        name: Some(binding.name.clone()),
        labels: Some(labels(session, binding)),
        ..Default::default()
    };
    if binding.kind == CLUSTER_ROLE_BINDING {
        let api: Api<ClusterRoleBinding> = Api::all(state.kube.clone());
        let object = ClusterRoleBinding {
            metadata,
            role_ref,
            subjects,
        };
        exists_or_made(api.create(&PostParams::default(), &object).await)
    } else {
        let api: Api<RoleBinding> = Api::namespaced(state.kube.clone(), &binding.namespace);
        let object = RoleBinding {
            metadata,
            role_ref,
            subjects,
        };
        exists_or_made(api.create(&PostParams::default(), &object).await)
    }
}

async fn delete_binding(state: &AppState, binding: &KubeBinding) -> anyhow::Result<()> {
    let params = DeleteParams::default();
    if binding.kind == CLUSTER_ROLE_BINDING {
        let api: Api<ClusterRoleBinding> = Api::all(state.kube.clone());
        gone(api.delete(&binding.name, &params).await)
    } else {
        let api: Api<RoleBinding> = Api::namespaced(state.kube.clone(), &binding.namespace);
        gone(api.delete(&binding.name, &params).await)
    }
}

fn exists_or_made<T>(result: kube::Result<T>) -> anyhow::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 409 => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn gone<T>(result: kube::Result<T>) -> anyhow::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// At startup, and whenever a level's rules change: every session with anything of `kube` is reconciled, through its
/// egress where it's acting.
pub async fn reconcile_all(state: &AppState) {
    match records::sessions(&state.db).await {
        Ok(ids) => {
            for id in ids {
                follow(state, id).await;
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "listing the sessions with Kubernetes access to reconcile")
        }
    }
}

/// Reconciles one session: through its egress if it's acting, on its own otherwise.
pub async fn follow(state: &AppState, id: Uuid) {
    let acting = match db::get_session(&state.db, id).await {
        Ok(Some(session)) => session.not_acting().is_none(),
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a session to reconcile its Kubernetes access");
            return;
        }
    };
    if acting {
        crate::lifecycle::reapply_egress(state, id);
    } else if let Err(e) = reconcile_idle(state, id).await {
        tracing::warn!(session = %id, error = %e, "reconciling a parked session's Kubernetes access");
    }
}

/// Follows the levels' rules: when one changes, the grants of it are suspended, and their sessions lose that access.
pub fn follow_levels(state: &AppState) {
    let state = state.clone();
    let mut changes = state.kube_access.subscribe();
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            reconcile_all(&state).await;
        }
    });
}

/// Where `~/.kube/config` points the session's kubectl while it holds Kubernetes access: the API server by the name
/// the kube listener's certificate covers, in the first namespace of its grants.
pub async fn config_for(state: &AppState, id: Uuid) -> Option<sloppod_protocol::link::KubeConfig> {
    if !state.kube_access.settings.enabled() {
        return None;
    }
    let grants = match records::live_grants(&state.db, id).await {
        Ok(grants) => grants,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a session's kube grants for its kubeconfig");
            return None;
        }
    };
    let first = grants.first()?;
    Some(sloppod_protocol::link::KubeConfig {
        server: format!(
            "https://kubernetes.default.svc.{}",
            state.config.cluster_domain
        ),
        namespace: kube_access::bound_in(&first.params).and_then(|ns| ns.into_iter().next()),
    })
}

/// Tells the session's supervisor where kubectl reaches the API server now, after its grants changed.
pub async fn send_config(state: &AppState, id: Uuid) {
    if let Some(agent) = state.hub.agent(id).await {
        agent.send_kube_config(config_for(state, id).await);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sloppod_base::kube_access::Settings;

    #[test]
    fn a_grant_binds_in_each_namespace_or_cluster_wide_while_it_s_as_approved() {
        let access = KubeAccess::new(
            Settings {
                levels: vec![("read".into(), "r".into())],
                namespaces: vec!["a".into()],
                ..Default::default()
            },
            None,
        );
        access.set_level("read", Some(&json!({"rules": []})));
        let hash = sloppod_base::kube_access::rules_hash(&[]);
        let grant = |params: serde_json::Value| records::KubeGrant {
            id: Uuid::now_v7(),
            params,
            expires_at: None,
        };
        let grants = vec![
            grant(
                json!({"level": "read", "cluster_role": "r", "rules_hash": hash, "namespaces": ["a", "b"]}),
            ),
            grant(
                json!({"level": "read", "cluster_role": "r", "rules_hash": hash, "cluster": true}),
            ),
            grant(
                json!({"level": "read", "cluster_role": "r", "rules_hash": "old", "namespaces": ["a"]}),
            ),
        ];
        let wanted = desired(&access, &grants);
        let kinds: Vec<(&str, &str)> = wanted
            .iter()
            .map(|(b, _)| (b.kind.as_str(), b.namespace.as_str()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("RoleBinding", "a"),
                ("RoleBinding", "b"),
                ("ClusterRoleBinding", "")
            ]
        );
        assert!(wanted.iter().all(|(_, role)| role == "r"));
    }
}
