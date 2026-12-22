//! Session pods as agent-sandbox `Sandbox`es (ADR 16).

use async_trait::async_trait;
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, Patch, PatchParams,
};
use serde_json::json;
use sloppod_contracts::{
    Error, InstallerToken, Manifest, PlacementBackend, PlacementSpec, ResizeAsked, Result,
    Unschedulable, Volume,
};
use sloppod_protocol::tool_store;

pub const WORKDIR: &str = "/workspace";
pub const TOKEN_DIR: &str = "/var/run/secrets/sloppod";
/// Where in-cluster Kubernetes clients look for their CA, token and namespace.
pub const KUBE_IN_CLUSTER: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The home directory in a session pod with its workspace at `workdir`: `HOME` for everything it runs.
pub fn home_dir(workdir: &str) -> String {
    format!("{workdir}/home")
}

/// How many jobs cargo runs at once in a session pod with `memory` (a Kubernetes quantity): about one per GiB, at
/// least 2. Left to itself, cargo runs one per CPU the pod sees, which is all of the node's, and a fresh build of a
/// large dependency tree outgrows the pod: sloppod's own peaked at about 4.9 GB with 20 jobs, and 2 GB with 4.
pub fn build_jobs(memory: &str) -> Option<u64> {
    let bytes = sloppod_contracts::storage_bytes(memory)?;
    Some((bytes >> 30).max(2))
}

pub fn sandbox_name(session_id: &str) -> String {
    format!("sloppod-{session_id}")
}

/// The session's workspace volume claim, as agent-sandbox names it from the Sandbox's `workdir` claim template.
fn claim_name(session_id: &str) -> String {
    format!("workdir-{}", sandbox_name(session_id))
}

/// The session a claim is the workspace volume of, by its name.
fn claim_session(name: &str) -> Option<&str> {
    name.strip_prefix("workdir-sloppod-")
        .filter(|rest| rest.parse::<uuid::Uuid>().is_ok())
}

/// A quantity kube gives, as bytes: none when the claim doesn't give it, or gives one that can't be read.
fn quantity(
    quantity: Option<&k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
) -> Option<u64> {
    sloppod_contracts::storage_bytes(&quantity?.0)
}

/// A claim as the runtime sees it (#479): what it asks for, what's provisioned, and whether a resize is under way.
fn volume_of(claim: &k8s_openapi::api::core::v1::PersistentVolumeClaim) -> Option<Volume> {
    let name = claim.metadata.name.clone()?;
    let spec = claim.spec.as_ref();
    Some(Volume {
        session_id: claim_session(&name).map(str::to_owned),
        requested: quantity(
            spec.and_then(|spec| spec.resources.as_ref())
                .and_then(|resources| resources.requests.as_ref())
                .and_then(|requests| requests.get("storage")),
        ),
        capacity: quantity(
            claim
                .status
                .as_ref()
                .and_then(|status| status.capacity.as_ref())
                .and_then(|capacity| capacity.get("storage")),
        ),
        resizing: resizing(claim),
        name,
    })
}

/// Whether a volume can only be mounted on one node: a local volume, or one whose node affinity names a node in
/// every term (`kubernetes.io/hostname`, as local-path's does, or a driver's own `…/node` or `…/hostname` key). A
/// zone in its affinity, as zonal block storage has, still lets it follow a pod to another node in the zone.
fn tied_to_node(volume: &k8s_openapi::api::core::v1::PersistentVolume) -> bool {
    let Some(spec) = volume.spec.as_ref() else {
        return false;
    };
    if spec.local.is_some() || spec.host_path.is_some() {
        return true;
    }
    let Some(terms) = spec
        .node_affinity
        .as_ref()
        .and_then(|affinity| affinity.required.as_ref())
        .map(|required| &required.node_selector_terms)
    else {
        return false;
    };
    let names_node = |key: &str| {
        key == "kubernetes.io/hostname" || key.ends_with("/node") || key.ends_with("/hostname")
    };
    !terms.is_empty()
        && terms.iter().all(|term| {
            term.match_expressions
                .iter()
                .flatten()
                .chain(term.match_fields.iter().flatten())
                .any(|requirement| {
                    names_node(&requirement.key) || requirement.key == "metadata.name"
                })
        })
}

/// Whether the claim says an expansion is on its way: the resizer still provisioning what it asked for, or a
/// filesystem resize waiting for the pod to be restarted to finish it (#479).
fn resizing(claim: &k8s_openapi::api::core::v1::PersistentVolumeClaim) -> bool {
    claim
        .status
        .as_ref()
        .and_then(|status| status.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                condition.status == "True"
                    && matches!(
                        condition.type_.as_str(),
                        "Resizing" | "FileSystemResizePending"
                    )
            })
        })
}

pub struct AgentSandbox {
    api: Api<DynamicObject>,
    pods: Api<k8s_openapi::api::core::v1::Pod>,
    claims: Api<k8s_openapi::api::core::v1::PersistentVolumeClaim>,
    /// The volumes claims are bound to, cluster-wide: whether one is tied to a node (ADR 39).
    persistent_volumes: Api<k8s_openapi::api::core::v1::PersistentVolume>,
    service_account: String,
    pull_policy: String,
    /// The PriorityClass every session pod runs at: one for all of them, which room-making relies on (`room` in
    /// sloppod-lifecycle).
    priority_class: Option<String>,
    /// The tool store's installer (ADR 12), where the chart provisions a store.
    tool_store: Option<crate::tool_store::Installer>,
    /// What's known of session pods, e.g. whether one can't be scheduled.
    index: crate::pods::PodIndex,
}

impl AgentSandbox {
    pub fn new(
        client: kube::Client,
        namespace: &str,
        service_account: String,
        pull_policy: String,
        index: crate::pods::PodIndex,
    ) -> Self {
        let gvk = GroupVersionKind::gvk("agents.x-k8s.io", "v1beta1", "Sandbox");
        let resource = ApiResource::from_gvk_with_plural(&gvk, "sandboxes");
        Self {
            api: Api::namespaced_with(client.clone(), namespace, &resource),
            pods: Api::namespaced(client.clone(), namespace),
            persistent_volumes: Api::all(client.clone()),
            claims: Api::namespaced(client, namespace),
            service_account,
            pull_policy,
            priority_class: None,
            index,
            tool_store: None,
        }
    }

    /// With the PriorityClass session pods run at. It has to exist already: the chart doesn't create it.
    pub fn with_priority_class(mut self, class: String) -> Self {
        self.priority_class = Some(class);
        self
    }

    /// With the tool store's installer (ADR 12).
    pub fn with_tool_store(mut self, installer: crate::tool_store::Installer) -> Self {
        self.tool_store = Some(installer);
        self
    }
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::new(e.to_string())
}

/// The `Sandbox` a session is placed as: one pod with the session's workspace volume. With `spec.clone_from` set,
/// that volume starts as a copy of another session's claim — `dataSource` makes the cluster clone it, which only a
/// storage class that supports cloning can do (#478). Nothing here checks that: the session's supervisor is told the
/// workspace was copied, and the runtime falls back to a fresh one when the clone never arrives.
///
/// With `store_claim`, the pod mounts the tool store read-only (ADR 12), and its supervisor is told where.
fn sandbox(
    spec: &PlacementSpec,
    service_account: &str,
    pull_policy: &str,
    priority_class: Option<&str>,
    store_claim: Option<&str>,
) -> serde_json::Value {
    let mut env: Vec<_> = spec
        .env
        .iter()
        .map(|(k, v)| json!({"name": k, "value": v}))
        .collect();
    let mut mounts = vec![
        json!({"name": "workdir", "mountPath": WORKDIR}),
        json!({"name": "sloppod-token", "mountPath": TOKEN_DIR, "readOnly": true}),
        // The in-cluster path, which the supervisor fills with the runtime's CA and a placeholder token for tools that
        // only read it (ADR 11, 2026-12-10): neither is a credential, so every pod has it.
        json!({"name": "kube-in-cluster", "mountPath": KUBE_IN_CLUSTER}),
    ];
    let mut volumes = vec![
        json!({
            "name": "sloppod-token",
            "projected": {"sources": [{"serviceAccountToken": {
                "audience": "sloppod",
                "expirationSeconds": 3600,
                "path": "token",
            }}]},
        }),
        json!({"name": "kube-in-cluster", "emptyDir": {"sizeLimit": "1Mi"}}),
    ];
    if let Some(claim) = store_claim {
        env.push(json!({"name": tool_store::SESSION_ENV, "value": tool_store::SESSION_MOUNT}));
        mounts.push(
            json!({"name": "tool-store", "mountPath": tool_store::SESSION_MOUNT, "readOnly": true}),
        );
        volumes.push(json!({
            "name": "tool-store",
            "persistentVolumeClaim": {"claimName": claim, "readOnly": true},
        }));
    }
    let mut limits = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    if let Some(memory) = &spec.memory {
        limits.insert("memory".into(), json!(memory));
        requests.insert("memory".into(), json!(memory));
    }
    if let Some(cpu) = &spec.cpu {
        requests.insert("cpu".into(), json!(cpu));
    }
    let mut claim = json!({
        "accessModes": ["ReadWriteOnce"],
        "resources": {"requests": {"storage": spec.storage_size}},
    });
    if let Some(class) = &spec.storage_class {
        claim["storageClassName"] = json!(class);
    }
    if let Some(from) = &spec.clone_from {
        claim["dataSource"] = json!({"kind": "PersistentVolumeClaim", "name": claim_name(from)});
    }
    let mut sandbox = json!({
        "apiVersion": "agents.x-k8s.io/v1beta1",
        "kind": "Sandbox",
        "metadata": {"name": sandbox_name(&spec.session_id), "labels": spec.labels},
        "spec": {
            "operatingMode": "Running",
            "podTemplate": {
                "metadata": {"labels": spec.labels},
                "spec": {
                    "serviceAccountName": service_account,
                    "automountServiceAccountToken": false,
                    "enableServiceLinks": false,
                    "terminationGracePeriodSeconds": 90,
                    "securityContext": {
                        "runAsUser": 1000,
                        "runAsGroup": 1000,
                        "fsGroup": 1000,
                        // Re-own the volume only when its root isn't already the fsGroup, not on every mount:
                        // a workdir with many files (node_modules, git objects) is slow to chown each time,
                        // so a remounted session pod would otherwise stall while the kubelet walks it.
                        "fsGroupChangePolicy": "OnRootMismatch",
                        "runAsNonRoot": true,
                        "seccompProfile": {"type": "RuntimeDefault"},
                    },
                    "containers": [{
                        "name": "session",
                        "image": spec.image,
                        "imagePullPolicy": pull_policy,
                        "env": env,
                        "resources": {"limits": limits, "requests": requests},
                        // The supervisor keeps the agent through link drops; a link down past its grace
                        // period (or a wedged supervisor) restarts the container (ADR 17).
                        "livenessProbe": {
                            "exec": {"command": ["sloppod-supervisor", "--check"]},
                            "periodSeconds": 30,
                            "failureThreshold": 3,
                        },
                        "volumeMounts": mounts,
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "capabilities": {"drop": ["ALL"]},
                        },
                    }],
                    "volumes": volumes,
                },
            },
            "volumeClaimTemplates": [{"metadata": {"name": "workdir"}, "spec": claim}],
        },
    });
    if let Some(class) = priority_class {
        sandbox["spec"]["podTemplate"]["spec"]["priorityClassName"] = json!(class);
    }
    sandbox
}

/// Applies `sandbox` over a Sandbox that exists already as `existing` keeping the volume claim templates it has: the
/// API server refuses to change them, and what [`sandbox`] builds from the session's state now can differ from what
/// the Sandbox was created with. A copied workspace's `dataSource` goes once the copy is taken over (or given up on),
/// its size follows the parent's volume, which can grow, and the configured size can change. The claim is made once,
/// so the template has nothing more to say once the Sandbox exists.
fn keep_claim_templates(sandbox: &mut serde_json::Value, existing: &serde_json::Value) {
    if let Some(templates) = existing["spec"].get("volumeClaimTemplates") {
        sandbox["spec"]["volumeClaimTemplates"] = templates.clone();
    }
}

/// The patch of a pod's `resize` subresource that sets its session container's memory request and limit together to
/// `bytes` (ADR 39), which keeps them equal.
fn resize_patch(bytes: u64) -> serde_json::Value {
    let memory = sloppod_contracts::quantity(bytes);
    json!({"spec": {"containers": [{
        "name": "session",
        "resources": {"requests": {"memory": memory}, "limits": {"memory": memory}},
    }]}})
}

/// Whether the API server refused a resize as more than the pod's node has allocatable (ADR 39): a 403 that leaves the
/// pod as it was, with no condition to say so.
fn too_big(code: u16, message: &str) -> bool {
    code == 403 && message.contains("allocatable")
}

/// Whether a Sandbox is set to run its pod: not suspended (`Running` is the default), and not being deleted.
fn runs(sandbox: &DynamicObject) -> bool {
    sandbox.metadata.deletion_timestamp.is_none()
        && sandbox.data["spec"]["operatingMode"].as_str() != Some("Suspended")
}

#[async_trait]
impl PlacementBackend for AgentSandbox {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("placement-agent-sandbox")
    }

    async fn ensure(&self, spec: &PlacementSpec) -> Result<()> {
        let name = sandbox_name(&spec.session_id);
        let mut sandbox = sandbox(
            spec,
            &self.service_account,
            &self.pull_policy,
            self.priority_class.as_deref(),
            self.tool_store.as_ref().map(|installer| installer.claim()),
        );
        if let Some(existing) = self.api.get_opt(&name).await.map_err(err)? {
            keep_claim_templates(&mut sandbox, &existing.data);
        }
        self.api
            .patch(
                &name,
                &PatchParams::apply("sloppod").force(),
                &Patch::Apply(&sandbox),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn run_installer(&self, job: &str, github_token: InstallerToken<'_>) -> Result<String> {
        match &self.tool_store {
            Some(installer) => installer.run(job, github_token).await,
            None => Err(Error::new(
                "the runtime has no tool store (the chart's `toolStore.enabled`)",
            )),
        }
    }

    /// Whether the session's Sandbox and its claim are both gone (#478). A Sandbox being deleted still answers, and a
    /// placement applied to it is thrown away with it, so both are asked of the API server rather than a cache.
    async fn removed(&self, session_id: &str) -> Result<bool> {
        if self
            .api
            .get_opt(&sandbox_name(session_id))
            .await
            .map_err(err)?
            .is_some()
        {
            return Ok(false);
        }
        Ok(self
            .claims
            .get_opt(&claim_name(session_id))
            .await
            .map_err(err)?
            .is_none())
    }

    /// Whether a session's volume is there to copy (#478): its claim exists and the cluster has provisioned it.
    async fn can_copy_workspace(&self, from: &str) -> Result<bool> {
        Ok(self
            .volume(from)
            .await?
            .is_some_and(|volume| volume.capacity.is_some()))
    }

    async fn suspend(&self, session_id: &str) -> Result<()> {
        let patch = json!({"spec": {"operatingMode": "Suspended"}});
        match self
            .api
            .patch(
                &sandbox_name(session_id),
                &PatchParams::default(),
                &Patch::Merge(&patch),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(err(e)),
        }
    }

    async fn replace_pod(&self, session_id: &str) -> Result<()> {
        // The Sandbox stays as it is, so its controller starts a new pod from the current spec in its place.
        // Deleting gracefully gives the supervisor its shutdown: the report and the transcript sync.
        let selector = format!("{}={session_id}", crate::pods::SESSION_LABEL);
        self.pods
            .delete_collection(
                &DeleteParams::default(),
                &kube::api::ListParams::default().labels(&selector),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn delete(&self, session_id: &str) -> Result<()> {
        let gone = |result: kube::Result<_>| match result {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(err(e)),
        };
        // The Sandbox owns its pod and volume claim, so they go with it; the claim is deleted by name as well, for
        // one left without its Sandbox (#455).
        gone(
            self.api
                .delete(&sandbox_name(session_id), &DeleteParams::foreground())
                .await
                .map(|_| ()),
        )?;
        gone(
            self.claims
                .delete(&claim_name(session_id), &DeleteParams::default())
                .await
                .map(|_| ()),
        )
    }

    async fn sessions(&self) -> Result<Vec<String>> {
        let selector = kube::api::ListParams::default().labels(crate::pods::SESSION_LABEL);
        let mut sessions: Vec<String> = self
            .api
            .list(&selector)
            .await
            .map_err(err)?
            .items
            .iter()
            .filter_map(|sandbox| {
                sandbox
                    .metadata
                    .labels
                    .as_ref()?
                    .get(crate::pods::SESSION_LABEL)
                    .cloned()
            })
            .collect();
        let claims = self
            .claims
            .list(&kube::api::ListParams::default())
            .await
            .map_err(err)?;
        sessions.extend(
            claims.items.iter().filter_map(|claim| {
                claim_session(claim.metadata.name.as_deref()?).map(str::to_owned)
            }),
        );
        sessions.sort();
        sessions.dedup();
        Ok(sessions)
    }

    async fn running(&self) -> Result<Option<Vec<String>>> {
        let selector = kube::api::ListParams::default().labels(crate::pods::SESSION_LABEL);
        let sandboxes = self.api.list(&selector).await.map_err(err)?;
        Ok(Some(
            sandboxes
                .items
                .iter()
                .filter(|sandbox| runs(sandbox))
                .filter_map(|sandbox| {
                    sandbox
                        .metadata
                        .labels
                        .as_ref()?
                        .get(crate::pods::SESSION_LABEL)
                        .cloned()
                })
                .collect(),
        ))
    }

    async fn volumes(&self) -> Result<Vec<Volume>> {
        let claims = self
            .claims
            .list(&kube::api::ListParams::default())
            .await
            .map_err(err)?;
        Ok(claims
            .items
            .iter()
            // Only sessions' workspace claims: the namespace may hold others.
            .filter_map(volume_of)
            .filter(|volume| volume.session_id.is_some())
            .collect())
    }

    async fn volume(&self, session_id: &str) -> Result<Option<Volume>> {
        let claim = self
            .claims
            .get_opt(&claim_name(session_id))
            .await
            .map_err(err)?;
        Ok(claim.as_ref().and_then(volume_of))
    }

    async fn grow_volume(&self, session_id: &str, size: u64) -> Result<()> {
        // A merge patch, so the claim's other requests survive it. The storage class has to allow expansion, or the
        // cluster refuses it here.
        let patch = json!({"spec": {"resources": {"requests": {"storage": size.to_string()}}}});
        self.claims
            .patch(
                &claim_name(session_id),
                &PatchParams::default(),
                &Patch::Merge(&patch),
            )
            .await
            .map(|_| ())
            .map_err(err)
    }

    async fn resize_memory(&self, session_id: &str, bytes: u64) -> Result<ResizeAsked> {
        let session = session_id.parse().map_err(err)?;
        let pod = self
            .index
            .session_pod(session)
            .ok_or_else(|| Error::new("the session has no live pod to resize"))?;
        let patch = resize_patch(bytes);
        match self
            .pods
            .patch_subresource(
                "resize",
                &pod.name,
                &PatchParams::default(),
                &Patch::Strategic(&patch),
            )
            .await
        {
            Ok(_) => Ok(ResizeAsked::Asked),
            Err(kube::Error::Api(e)) if too_big(e.code, &e.message) => {
                Ok(ResizeAsked::TooBig(e.message))
            }
            Err(e) => Err(err(e)),
        }
    }

    async fn delete_pod(
        &self,
        name: &str,
        uid: &str,
        resource_version: Option<&str>,
    ) -> Result<bool> {
        let params = DeleteParams {
            preconditions: Some(kube::api::Preconditions {
                uid: Some(uid.to_owned()),
                resource_version: resource_version.map(str::to_owned),
            }),
            ..DeleteParams::default()
        };
        match self.pods.delete(name, &params).await {
            Ok(_) => Ok(true),
            // Gone, or no longer the pod it was: another pod under its name, or this one changed.
            Err(kube::Error::Api(e)) if e.code == 404 || e.code == 409 => Ok(false),
            Err(e) => Err(err(e)),
        }
    }

    async fn volume_follows(&self, session_id: &str) -> Result<bool> {
        let Some(claim) = self
            .claims
            .get_opt(&claim_name(session_id))
            .await
            .map_err(err)?
        else {
            return Ok(false);
        };
        let Some(bound) = claim.spec.and_then(|spec| spec.volume_name) else {
            return Ok(false);
        };
        let volume = self.persistent_volumes.get_opt(&bound).await.map_err(err)?;
        Ok(volume.is_some_and(|volume| !tied_to_node(&volume)))
    }

    fn unschedulable(&self) -> Vec<Unschedulable> {
        self.index.unschedulable()
    }

    async fn pod_gone(&self, session_id: &str) -> Result<bool> {
        let selector = format!("{}={session_id}", crate::pods::SESSION_LABEL);
        let pods = self
            .pods
            .list(&kube::api::ListParams::default().labels(&selector))
            .await
            .map_err(err)?;
        Ok(pods.items.is_empty())
    }

    fn has_pod(&self, session_id: &str) -> bool {
        session_id
            .parse()
            .is_ok_and(|session| self.index.has_pod(session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_tied_to_a_node_cannot_follow_its_pod() {
        let volume = |spec: serde_json::Value| -> k8s_openapi::api::core::v1::PersistentVolume {
            serde_json::from_value(json!({"metadata": {"name": "pv"}, "spec": spec})).unwrap()
        };
        let affinity = |key: &str| {
            json!({"nodeAffinity": {"required": {"nodeSelectorTerms": [
                {"matchExpressions": [{"key": key, "operator": "In", "values": ["a"]}]}
            ]}}})
        };
        // local-path's.
        assert!(tied_to_node(&volume(affinity("kubernetes.io/hostname"))));
        assert!(tied_to_node(&volume(affinity("topology.topolvm.io/node"))));
        assert!(tied_to_node(&volume(json!({"local": {"path": "/mnt"}}))));
        // Zonal block storage: any node in the zone.
        assert!(!tied_to_node(&volume(affinity(
            "topology.kubernetes.io/zone"
        ))));
        // Network storage with no affinity, such as Ceph RBD.
        assert!(!tied_to_node(&volume(
            json!({"csi": {"driver": "rbd.csi.ceph.com", "volumeHandle": "x"}})
        )));
    }

    #[test]
    fn a_sandbox_runs_unless_suspended_or_being_deleted() {
        let sandbox = |mode: Option<&str>, deleting: bool| {
            let mut spec = json!({"podTemplate": {}});
            if let Some(mode) = mode {
                spec["operatingMode"] = json!(mode);
            }
            let mut metadata = json!({"name": "sloppod-s"});
            if deleting {
                metadata["deletionTimestamp"] = json!("2026-12-08T16:00:00Z");
            }
            serde_json::from_value::<DynamicObject>(json!({
                "apiVersion": "agents.x-k8s.io/v1beta1",
                "kind": "Sandbox",
                "metadata": metadata,
                "spec": spec,
            }))
            .unwrap()
        };
        assert!(runs(&sandbox(Some("Running"), false)));
        assert!(runs(&sandbox(None, false)));
        assert!(!runs(&sandbox(Some("Suspended"), false)));
        assert!(!runs(&sandbox(Some("Running"), true)));
    }

    #[test]
    fn reads_what_a_claim_is_and_what_it_asks_for() {
        let claim: k8s_openapi::api::core::v1::PersistentVolumeClaim =
            serde_json::from_value(json!({
                "metadata": {"name": "workdir-sloppod-0194f0a2-0000-7000-8000-000000000000"},
                "spec": {"resources": {"requests": {"storage": "30Gi"}}},
                "status": {"capacity": {"storage": "20Gi"}},
            }))
            .unwrap();
        let volume = volume_of(&claim).unwrap();
        assert_eq!(
            volume.session_id.as_deref(),
            Some("0194f0a2-0000-7000-8000-000000000000")
        );
        assert_eq!(volume.requested, Some(30 << 30));
        assert_eq!(volume.capacity, Some(20 << 30));
        assert!(volume.growing());
        assert_eq!(claim_session("data-postgres-0"), None);

        // Waiting for its pod to be restarted before the filesystem can catch up.
        let claim: k8s_openapi::api::core::v1::PersistentVolumeClaim =
            serde_json::from_value(json!({
                "metadata": {"name": "workdir-sloppod-0194f0a2-0000-7000-8000-000000000000"},
                "spec": {"resources": {"requests": {"storage": "30Gi"}}},
                "status": {
                    "capacity": {"storage": "30Gi"},
                    "conditions": [{"type": "FileSystemResizePending", "status": "True"}],
                },
            }))
            .unwrap();
        let volume = volume_of(&claim).unwrap();
        assert_eq!(volume.size(), Some(30 << 30));
        assert!(volume.growing());

        // A claim of no session, e.g. another workload's in the same namespace.
        let other: k8s_openapi::api::core::v1::PersistentVolumeClaim =
            serde_json::from_value(json!({"metadata": {"name": "data-postgres-0"}})).unwrap();
        assert_eq!(volume_of(&other).unwrap().session_id, None);
    }

    #[test]
    fn build_jobs_follow_the_pods_memory() {
        assert_eq!(build_jobs("4Gi"), Some(4));
        assert_eq!(build_jobs("8Gi"), Some(8));
        assert_eq!(build_jobs("6G"), Some(5));
        assert_eq!(build_jobs("1Gi"), Some(2));
        assert_eq!(build_jobs("512Mi"), Some(2));
        assert_eq!(build_jobs("lots"), None);
    }

    /// What a session is placed as: its claim asks for the clone when it starts as a copy of another session's
    /// volume, and for nothing else otherwise (#478).
    #[test]
    fn a_copied_workspace_clones_the_claim_it_starts_from() {
        let spec = |clone_from: Option<&str>| PlacementSpec {
            session_id: "0194f0a2-0000-7000-8000-000000000000".into(),
            image: "session:1".into(),
            labels: Default::default(),
            env: Vec::new(),
            cpu: None,
            memory: None,
            storage_size: "30Gi".into(),
            storage_class: Some("standard".into()),
            clone_from: clone_from.map(str::to_owned),
        };
        let claim = |spec: &PlacementSpec| {
            sandbox(spec, "session", "IfNotPresent", None, None)["spec"]["volumeClaimTemplates"][0]
                ["spec"]
                .clone()
        };
        let copied = claim(&spec(Some("0194f0a2-0000-7000-8000-0000000000aa")));
        assert_eq!(
            copied["dataSource"],
            json!({
                "kind": "PersistentVolumeClaim",
                "name": "workdir-sloppod-0194f0a2-0000-7000-8000-0000000000aa",
            })
        );
        assert_eq!(copied["resources"]["requests"]["storage"], json!("30Gi"));
        assert_eq!(copied["storageClassName"], json!("standard"));

        // A workspace of its own copies nothing, and asks for no storage class when none is configured.
        let fresh = claim(&spec(None));
        assert_eq!(fresh.get("dataSource"), None);
        assert_eq!(
            claim(&PlacementSpec {
                storage_class: None,
                ..spec(None)
            })
            .get("storageClassName"),
            None
        );
    }

    /// A copied session placed again after its parent's volume grew, or after the copy was taken over or its parent's
    /// volume went (so it's no longer placed as a clone), keeps the claim template its Sandbox was created with:
    /// the API server refuses to change `volumeClaimTemplates`, and the session would never place again. The rest of
    /// the Sandbox still follows the new placement.
    #[test]
    fn an_existing_sandbox_keeps_its_claim_template() {
        let spec = |storage_size: &str, clone_from: Option<&str>| PlacementSpec {
            session_id: "0194f0a2-0000-7000-8000-000000000000".into(),
            image: "session:1".into(),
            labels: Default::default(),
            env: Vec::new(),
            cpu: None,
            memory: None,
            storage_size: storage_size.into(),
            storage_class: Some("standard".into()),
            clone_from: clone_from.map(str::to_owned),
        };
        let parent = Some("0194f0a2-0000-7000-8000-0000000000aa");
        let created = sandbox(&spec("30Gi", parent), "session", "IfNotPresent", None, None);
        for later in [
            // The parent's volume grew past the configured size.
            spec("53687091200", parent),
            // The copy was taken over, or the parent's volume is gone.
            spec("30Gi", None),
            spec("53687091200", None),
        ] {
            let mut applied = sandbox(
                &PlacementSpec {
                    image: "session:2".into(),
                    ..later
                },
                "session",
                "IfNotPresent",
                None,
                None,
            );
            assert_ne!(
                applied["spec"]["volumeClaimTemplates"],
                created["spec"]["volumeClaimTemplates"]
            );
            keep_claim_templates(&mut applied, &created);
            assert_eq!(
                applied["spec"]["volumeClaimTemplates"],
                created["spec"]["volumeClaimTemplates"]
            );
            assert_eq!(
                applied["spec"]["podTemplate"]["spec"]["containers"][0]["image"],
                json!("session:2")
            );
        }

        // A Sandbox with no template to keep (none applied by sloppod) is left to the new one.
        let mut applied = sandbox(&spec("30Gi", None), "session", "IfNotPresent", None, None);
        let fresh = applied["spec"]["volumeClaimTemplates"].clone();
        keep_claim_templates(&mut applied, &json!({"spec": {}}));
        assert_eq!(applied["spec"]["volumeClaimTemplates"], fresh);
    }

    /// With a tool store (ADR 12), a session pod mounts it read-only and its supervisor is told where; without one,
    /// neither.
    #[test]
    fn a_session_pod_mounts_the_tool_store_read_only() {
        let spec = PlacementSpec {
            session_id: "0194f0a2-0000-7000-8000-000000000000".into(),
            image: "session:1".into(),
            labels: Default::default(),
            env: vec![("A".into(), "b".into())],
            cpu: None,
            memory: None,
            storage_size: "30Gi".into(),
            storage_class: None,
            clone_from: None,
        };
        let pod = |store| {
            sandbox(&spec, "session", "IfNotPresent", None, store)["spec"]["podTemplate"]["spec"]
                .clone()
        };

        let with = pod(Some("sloppod-tool-store"));
        let container = &with["containers"][0];
        let mount = container["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "tool-store")
            .unwrap();
        assert_eq!(mount["mountPath"], json!(tool_store::SESSION_MOUNT));
        assert_eq!(mount["readOnly"], json!(true));
        let volume = with["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "tool-store")
            .unwrap();
        assert_eq!(
            volume["persistentVolumeClaim"],
            json!({"claimName": "sloppod-tool-store", "readOnly": true})
        );
        assert_eq!(
            container["env"],
            json!([
                {"name": "A", "value": "b"},
                {"name": tool_store::SESSION_ENV, "value": tool_store::SESSION_MOUNT},
            ])
        );

        let without = pod(None);
        assert!(!without.to_string().contains("tool-store"));
        assert_eq!(
            without["containers"][0]["env"],
            json!([{"name": "A", "value": "b"}])
        );
        assert_eq!(
            without["containers"][0]["volumeMounts"],
            json!([
                {"name": "workdir", "mountPath": WORKDIR},
                {"name": "sloppod-token", "mountPath": TOKEN_DIR, "readOnly": true},
                {"name": "kube-in-cluster", "mountPath": KUBE_IN_CLUSTER},
            ])
        );
    }

    /// Session pods run at the configured PriorityClass, and at none (the cluster's default) without one.
    #[test]
    fn a_session_pod_runs_at_the_configured_priority_class() {
        let spec = PlacementSpec {
            session_id: "0194f0a2-0000-7000-8000-000000000000".into(),
            image: "session:1".into(),
            labels: Default::default(),
            env: Vec::new(),
            cpu: None,
            memory: None,
            storage_size: "30Gi".into(),
            storage_class: None,
            clone_from: None,
        };
        let pod = |class| {
            sandbox(&spec, "session", "IfNotPresent", class, None)["spec"]["podTemplate"]["spec"]
                .clone()
        };
        assert_eq!(
            pod(Some("sloppod-sessions"))["priorityClassName"],
            json!("sloppod-sessions")
        );
        assert_eq!(pod(None).get("priorityClassName"), None);
    }
}
