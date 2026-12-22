//! Sessions' `kube` grants made real in RBAC (ADR 11, 2026-12-10): a ServiceAccount per session in sloppod's namespace,
//! and a RoleBinding (or ClusterRoleBinding) of each grant's level to it. Reconciled against the live grants under the
//! session's egress lock, at startup and on every grant change. Losing access tears the session's kube listener down
//! first, so no new request goes through it, then deletes the bindings that no longer hold; the listener is written
//! again for the grants left as the egress lands. Streams already open aren't ended by that: they end within the
//! listener's stream cap (`kube.maxStreamSeconds`, ADR 11).

use k8s_openapi::api::core::v1::ServiceAccount;
use k8s_openapi::api::rbac::v1::{ClusterRoleBinding, RoleBinding, RoleRef, Subject};
use kube::api::{Api, DeleteParams, ObjectMeta, PostParams};
use sloppod_base::kube_access::{self, KubeAccess, binding_name, params_hash, service_account};
use sloppod_db::kube::{self as records, KubeBinding};
use uuid::Uuid;

use crate::{AppState, db};

const ROLE_BINDING: &str = "RoleBinding";
const CLUSTER_ROLE_BINDING: &str = "ClusterRoleBinding";

/// The bindings a session's live grants call for: those still as approved (a grant whose level's rules changed
/// binds nothing), and the ones `recorded` for a grant whose level the watch hasn't read yet (as the runtime starts),
/// so streams open under it go on; the authorizer refuses its requests until the level is read, and that read
/// reconciles it.
pub fn desired(
    access: &KubeAccess,
    grants: &[records::KubeGrant],
    recorded: &[KubeBinding],
) -> Vec<(KubeBinding, String)> {
    let mut wanted = Vec::new();
    for grant in grants {
        if grant.expires_at.is_some_and(|at| at <= chrono::Utc::now()) {
            continue;
        }
        if access.pending(&grant.params) {
            let role = grant.params["cluster_role"].as_str().unwrap_or_default();
            wanted.extend(
                recorded
                    .iter()
                    .filter(|b| b.grant_id == grant.id)
                    .map(|b| (b.clone(), role.to_owned())),
            );
            continue;
        }
        if !kube_access::holds(access, &grant.params) {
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
    /// Names its kube listener: moved on each time its access is cut, so the listener for what it holds now is one it
    /// never had, and nothing opened under its access before goes on through it (ADR 11).
    pub epoch: String,
    /// Grants it held that no longer stand as approved (their level's rules or scope changed), revoked here, for its
    /// agent and UIs to be told once its egress lock is let go.
    pub revoked: Vec<sloppod_contracts::Grant>,
    /// The session's own namespace, made and fenced, where it holds one (ADR 13, 2026-12-22): its pod may reach it.
    pub workload_namespace: Option<String>,
}

impl Reconciled {
    /// What a session that couldn't be reconciled is left with: no kube listener and no redirect to one, until a
    /// reconcile works.
    pub fn failed() -> Self {
        Reconciled {
            live: false,
            cut: false,
            epoch: String::new(),
            revoked: Vec::new(),
            workload_namespace: None,
        }
    }
}

/// The sessions whose reconcile failed: how long the next try waits, and the try that's set, if one is. A timer whose
/// try is no longer the one set (a reconcile worked meanwhile, and another failed) does nothing.
static RETRYING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<Uuid, Retry>>> =
    std::sync::LazyLock::new(Default::default);
type Retry = (std::time::Duration, Option<u64>);
static RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tries a session's egress again, Kubernetes access and all, after one whose reconcile failed: once at a time per
/// session on this replica (each replica that saw it fail keeps its own), each try waiting longer, up to five minutes.
pub fn retry(state: &AppState, id: Uuid) {
    let (wait, this) = {
        let mut retrying = RETRYING.lock().expect("the kube retries");
        let (next, set) = retrying
            .entry(id)
            .or_insert((std::time::Duration::from_secs(5), None));
        if set.is_some() {
            return;
        }
        let this = RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *set = Some(this);
        let wait = *next;
        *next = (*next * 2).min(std::time::Duration::from_secs(300));
        (wait, this)
    };
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        match RETRYING.lock().expect("the kube retries").get_mut(&id) {
            Some((_, set)) if *set == Some(this) => *set = None,
            _ => return,
        }
        if let Err(e) = crate::lifecycle::apply_egress(&state, id).await {
            tracing::warn!(session = %id, error = %e, "applying egress again after a failed Kubernetes reconcile");
            retry(&state, id);
        }
    });
}

/// A session's reconcile worked: no try is pending for it.
pub fn reconciled(id: Uuid) {
    RETRYING.lock().expect("the kube retries").remove(&id);
}

/// Brings a session's ServiceAccount and bindings in line with its live grants: those of `session` as read under its
/// egress lock, which this runs under, before its egress is applied. A session that's gone or deleted wants none.
/// Bindings that no longer hold are deleted after its kube listener, with a teardown recorded until [`finish`] clears
/// it. Errors leave the records as they are, for the next try: the authorizer only refuses more. A session that has
/// never had Kubernetes access costs two reads and no API calls.
pub async fn reconcile(
    state: &AppState,
    id: Uuid,
    session: Option<&db::SessionRow>,
) -> anyhow::Result<Reconciled> {
    // Turned off, the chart takes back what the runtime would change RBAC with, so it leaves what's there to the
    // operator (docs/deploy.md): with no kube listener, nothing reaches the API through it.
    if !state.kube_access.settings.active() {
        return Ok(Reconciled {
            live: false,
            cut: false,
            epoch: String::new(),
            revoked: Vec::new(),
            workload_namespace: None,
        });
    }
    let id_text = id.to_string();
    let grants = match session {
        Some(session) => {
            let grants = records::live_grants(&state.db, id).await?;
            // Its own namespace outlives a deletion until the purge, so a session restored meanwhile has it back, and
            // goes with archiving, as its volume does (ADR 13, 2026-12-22). Other access goes as it's deleted.
            let archived = session.archived_at.is_some() || session.archive_started_at.is_some();
            let purging = session.deleted_at.is_some()
                && grants.iter().any(|g| kube_access::own(&g.params))
                && records::purging(&state.db, id).await?;
            grants
                .into_iter()
                .filter(|g| match kube_access::own(&g.params) {
                    true => !archived && !purging,
                    false => session.deleted_at.is_none(),
                })
                .collect()
        }
        None => Vec::new(),
    };

    // A grant whose level's rules or scope are known to have changed is revoked rather than left suspended, so putting
    // them back doesn't bring it back without another approval (ADR 2).
    let mut revoked = Vec::new();
    let mut kept = Vec::new();
    for grant in grants {
        if state.kube_access.changed(&grant.params) {
            if let Some(gone) = db::revoke_grant(&state.db, id, grant.id).await? {
                revoked.push(gone);
            }
        } else {
            kept.push(grant);
        }
    }
    let grants = kept;
    let recorded = records::bindings(&state.db, id).await?;
    let wanted = desired(&state.kube_access, &grants, &recorded);
    let tearing = records::in_teardown(&state.db, id).await?;
    if wanted.is_empty() && recorded.is_empty() && !tearing {
        return Ok(Reconciled {
            live: false,
            cut: false,
            epoch: String::new(),
            revoked,
            workload_namespace: None,
        });
    }
    let stale: Vec<&KubeBinding> = recorded
        .iter()
        .filter(|b| !wanted.iter().any(|(w, _)| w == *b))
        .collect();
    let cut = !stale.is_empty() || tearing;
    if cut {
        tracing::info!(session = %id, stale = stale.len(), tearing, "cutting a session's Kubernetes access");
        records::start_teardown(&state.db, id).await?;
        records::next_listener(&state.db, id).await?;
        // The listener first, so no new request goes through it; streams already open end within its stream cap.
        state
            .enforcer
            .cut_kube(&id_text)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        for binding in &stale {
            delete_binding(state, binding).await?;
        }
        // A namespace of the session's own goes once no binding wanted is in it, before its binding's record, which is
        // what says it's there, so a deletion that fails is tried again.
        for binding in &stale {
            if is_own_namespace(&binding.namespace)
                && !wanted.iter().any(|(w, _)| w.namespace == binding.namespace)
            {
                delete_namespace(state, &id_text, &binding.namespace).await?;
            }
        }
        if wanted.is_empty() {
            // Before its last binding's record goes, so a failure here is tried again.
            let api: Api<ServiceAccount> =
                Api::namespaced(state.kube.clone(), &state.config.namespace);
            gone(
                api.delete(&service_account(&id_text), &DeleteParams::default())
                    .await,
            )?;
            state.kube_access.forget_token(&id_text);
        }
        for binding in &stale {
            records::forget_binding(&state.db, binding).await?;
        }
    }
    // Recorded before anything is asked for: one whose creation didn't come back counts as made, for the authorizer,
    // and its record is what has the ServiceAccount cleaned up if it ends here.
    for (binding, _) in &wanted {
        if !recorded.contains(binding) {
            records::record_binding(&state.db, id, binding).await?;
        }
    }
    // The session's own namespace, made and fenced before it's bound, with its quota as the grant has it now: a quota
    // changed in place is applied here, and nothing else moves.
    let mut workload_namespace = None;
    for grant in grants
        .iter()
        .filter(|g| kube_access::own(&g.params) && wanted.iter().any(|(b, _)| b.grant_id == g.id))
    {
        workload_namespace = Some(ensure_namespace(state, &id_text, &grant.params).await?);
    }
    if !wanted.is_empty() {
        ensure_service_account(state, &id_text).await?;
    }
    // Every binding wanted, not only new ones: one recorded whose creation failed, or never went out, is made now.
    for (binding, role) in &wanted {
        create_binding(state, &id_text, binding, role).await?;
    }
    Ok(Reconciled {
        live: !wanted.is_empty(),
        cut,
        epoch: records::listener(&state.db, id).await?.to_string(),
        revoked,
        workload_namespace,
    })
}

/// Clears a session's teardown once its listener is written again for the grants left, or isn't needed.
pub async fn finish(state: &AppState, id: Uuid) -> anyhow::Result<()> {
    records::end_teardown(&state.db, id).await?;
    Ok(())
}

/// Whether a binding's namespace is one the runtime made for a session (ADR 13, 2026-12-22).
fn is_own_namespace(namespace: &str) -> bool {
    namespace.starts_with(sloppod_base::namespaces::PREFIX)
}

/// Makes the session's own namespace as its grant `params` call for, or brings it in line: the namespace with its
/// PodSecurity labels, its quota, its LimitRange and its network policy, each applied whole. Says its name.
async fn ensure_namespace(
    state: &AppState,
    session: &str,
    params: &serde_json::Value,
) -> anyhow::Result<String> {
    use k8s_openapi::api::core::v1::{LimitRange, Namespace, ResourceQuota};
    use kube::api::{Patch, PatchParams};
    use sloppod_base::namespaces;

    let settings = state
        .kube_access
        .settings
        .own
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("namespaces of sessions' own aren't offered"))?;
    let quota = namespaces::quota(params)
        .ok_or_else(|| anyhow::anyhow!("the namespace grant's quota can't be read"))?;
    let name = namespaces::name(session);
    let apply = PatchParams::apply("sloppod").force();
    let made = Api::<Namespace>::all(state.kube.clone())
        .patch(
            &name,
            &apply,
            &Patch::Apply(&namespaces::namespace_object(session)),
        )
        .await?;
    // One still going from an earlier grant or an archive is made again once it has gone: tried again till then.
    if made.metadata.deletion_timestamp.is_some() {
        anyhow::bail!("namespace {name} is still being deleted; it is made again once it has gone");
    }
    Api::<ResourceQuota>::namespaced(state.kube.clone(), &name)
        .patch(
            "sloppod",
            &apply,
            &Patch::Apply(&namespaces::quota_object(session, &quota)),
        )
        .await?;
    Api::<LimitRange>::namespaced(state.kube.clone(), &name)
        .patch(
            "sloppod",
            &apply,
            &Patch::Apply(&namespaces::limit_range_object(session, settings)),
        )
        .await?;
    state
        .enforcer
        .fence_namespace(&name, &sloppod_base::pods::pod_labels(session))
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(name)
}

/// Deletes a session's own namespace, and with it everything in it, and says it's gone only once it is: a namespace
/// still terminating is an error, so its binding's record stays and the deletion is tried again. Only the namespace
/// named for this session, labelled as its own, is deleted; anything else in a binding's place is left alone.
async fn delete_namespace(state: &AppState, session: &str, name: &str) -> anyhow::Result<()> {
    use k8s_openapi::api::core::v1::Namespace;
    use sloppod_base::namespaces;
    if state.kube_access.settings.own.is_none() || name != namespaces::name(session) {
        tracing::warn!(
            session,
            namespace = name,
            "not deleting a namespace that isn't the session's own"
        );
        return Ok(());
    }
    let api = Api::<Namespace>::all(state.kube.clone());
    let Some(found) = api.get_opt(name).await? else {
        return Ok(());
    };
    let labels = found.metadata.labels.unwrap_or_default();
    if labels.get(namespaces::SESSION_LABEL).map(String::as_str) != Some(session) {
        tracing::warn!(
            session,
            namespace = name,
            "not deleting a namespace that isn't labelled as the session's"
        );
        return Ok(());
    }
    if found.metadata.deletion_timestamp.is_none() {
        tracing::info!(namespace = name, "deleting a session's own namespace");
        gone(api.delete(name, &DeleteParams::default()).await)?;
    }
    match api.get_opt(name).await? {
        None => Ok(()),
        Some(_) => anyhow::bail!("namespace {name} is still being deleted"),
    }
}

/// Starts deleting a session's own namespace as part of archiving it (ADR 13, 2026-12-22), under the archive's locks:
/// one still terminating when the session wakes isn't kept but made again once it has gone. Its binding's record stays
/// until the reconcile sees it gone.
pub async fn release_namespace(state: &AppState, session: Uuid) -> anyhow::Result<()> {
    if state.kube_access.settings.own.is_none() {
        return Ok(());
    }
    let id = session.to_string();
    let name = sloppod_base::namespaces::name(&id);
    match delete_namespace(state, &id, &name).await {
        Ok(()) => Ok(()),
        // Deleting, not yet gone: enough for the archive.
        Err(_) if namespace_terminating(state, &name).await? => Ok(()),
        Err(e) => Err(e),
    }
}

async fn namespace_terminating(state: &AppState, name: &str) -> anyhow::Result<bool> {
    use k8s_openapi::api::core::v1::Namespace;
    Ok(Api::<Namespace>::all(state.kube.clone())
        .get_opt(name)
        .await?
        .is_some_and(|ns| ns.metadata.deletion_timestamp.is_some()))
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

/// At startup, and whenever a level's rules or the selector's namespaces change: every session with anything of `kube`
/// is reconciled under its egress lock, with its egress applied again where it's acting, tried until that works. The
/// listing is tried again too, backing off, so a database that's away for a moment doesn't leave a change unfollowed.
pub async fn reconcile_all(state: &AppState) {
    let mut wait = std::time::Duration::from_secs(1);
    loop {
        match records::sessions(&state.db).await {
            Ok(ids) => {
                for id in ids {
                    crate::lifecycle::reapply_egress(state, id);
                }
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "listing the sessions with Kubernetes access to reconcile; trying again");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(std::time::Duration::from_secs(60));
            }
        }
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

/// Where `~/.kube/config` points the session's kubectl on a deployment that offers `kube`: the API server by the name
/// the kube listener's certificate covers, in the first namespace of its grants.
pub async fn config_for(state: &AppState, id: Uuid) -> Option<sloppod_protocol::link::KubeConfig> {
    if !state.kube_access.settings.active() {
        return None;
    }
    let grants = match records::live_grants(&state.db, id).await {
        Ok(grants) => grants,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a session's kube grants for its kubeconfig");
            return None;
        }
    };
    // Written whether or not it holds a grant: it isn't a credential, and the server it names doesn't change, so a grant
    // made through a replica its link isn't on works before the file is sent again.
    Some(sloppod_protocol::link::KubeConfig {
        server: format!(
            "https://kubernetes.default.svc.{}",
            state.config.cluster_domain
        ),
        // Its own namespace first, where it holds one (ADR 13, 2026-12-22).
        namespace: grants
            .iter()
            .find(|g| kube_access::own(&g.params))
            .or(grants.first())
            .and_then(|first| kube_access::bound_in(&first.params))
            .and_then(|ns| ns.into_iter().next()),
        live: !grants.is_empty(),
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
                namespaces: vec!["a".into(), "b".into()],
                cluster: true,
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
        let wanted = desired(&access, &grants, &[]);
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

    #[test]
    fn a_grant_whose_level_is_unread_keeps_what_it_has_bound_and_nothing_else() {
        let access = KubeAccess::new(
            Settings {
                levels: vec![("read".into(), "r".into())],
                namespaces: vec!["a".into()],
                ..Default::default()
            },
            None,
        );
        let grant = |expires_at| records::KubeGrant {
            id: Uuid::now_v7(),
            params: json!({"level": "read", "cluster_role": "r", "rules_hash": "h", "namespaces": ["a"]}),
            expires_at,
        };
        let (live, ran_out, revoked) = (
            grant(None),
            grant(Some(chrono::Utc::now() - chrono::Duration::minutes(1))),
            grant(None),
        );
        let bound = |g: &records::KubeGrant| KubeBinding {
            grant_id: g.id,
            kind: ROLE_BINDING.into(),
            namespace: "a".into(),
            name: binding_name(&g.id),
            params_hash: params_hash(&g.params),
        };
        let recorded = vec![bound(&live), bound(&ran_out), bound(&revoked)];
        // The revoked grant is no longer among the live ones, and the one that ran out doesn't count: only the live
        // one's binding stays, so the others' count as stale and the listener is cut.
        let wanted = desired(&access, &[live.clone(), ran_out], &recorded);
        assert_eq!(wanted, vec![(bound(&live), "r".to_owned())]);
        // Read, it's judged as any other: a level read with other rules binds nothing.
        access.set_level("read", Some(&json!({"rules": []})));
        assert!(desired(&access, &[live], &recorded).is_empty());
    }
}
