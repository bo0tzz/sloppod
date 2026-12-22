//! Which pod belongs to which session, from a watch on session pods.

use std::collections::BTreeMap;

use futures::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::api::Api;
use kube::runtime::reflector::{self, Store};
use kube::runtime::{WatchStreamExt, watcher};
use sloppod_contracts::Unschedulable;
use uuid::Uuid;

pub const SESSION_LABEL: &str = "sloppod.dev/session";

/// The labels a session's egress policy selects its pod by.
pub fn pod_labels(session_id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(SESSION_LABEL.to_owned(), session_id.to_owned())])
}

#[derive(Clone)]
pub struct PodIndex {
    store: Store<Pod>,
    /// Whether the watch has listed the pods once; until then an empty store says nothing.
    ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

fn session_of(pod: &Pod) -> Option<Uuid> {
    pod.metadata
        .labels
        .as_ref()?
        .get(SESSION_LABEL)?
        .parse()
        .ok()
}

fn any_with_ip(pods: &[std::sync::Arc<Pod>], ip: &str) -> bool {
    pods.iter()
        .any(|pod| pod.status.as_ref().and_then(|s| s.pod_ip.as_deref()) == Some(ip))
}

/// Whether the session has a pod, live or still terminating. Until the watch has listed the pods (`listed`), a
/// session may have one the store doesn't know yet, so it's taken to have one.
fn has_pod(pods: &[std::sync::Arc<Pod>], session: Uuid, listed: bool) -> bool {
    !listed
        || pods.iter().any(|pod| {
            session_of(pod) == Some(session)
                && !matches!(
                    pod.status.as_ref().and_then(|s| s.phase.as_deref()),
                    Some("Succeeded" | "Failed")
                )
        })
}

/// The session's live pod: the image it runs, when it was made, and when it got through starting.
fn session_pod(pods: &[std::sync::Arc<Pod>], session: Uuid) -> Option<SessionPod> {
    pods.iter()
        .filter(|pod| session_of(pod) == Some(session) && is_live(pod))
        .find_map(|pod| {
            let image = pod
                .spec
                .as_ref()?
                .containers
                .iter()
                .find(|c| c.name == "session")?
                .image
                .clone()?;
            let made = pod.metadata.creation_timestamp.as_ref().and_then(time);
            let status = pod.status.as_ref();
            let condition = |kind: &str| {
                status?
                    .conditions
                    .as_ref()?
                    .iter()
                    .find(|c| c.type_ == kind && c.status == "True")?
                    .last_transition_time
                    .as_ref()
                    .and_then(time)
            };
            let container = status
                .and_then(|s| s.container_statuses.as_ref())
                .and_then(|statuses| statuses.iter().find(|c| c.name == "session"));
            let container_started = container
                .and_then(|c| c.state.as_ref()?.running.as_ref()?.started_at.as_ref())
                .and_then(time);
            // Its current state, while the watch hasn't seen it start again yet.
            let container_ended = container
                .and_then(|c| {
                    c.state
                        .as_ref()
                        .and_then(|s| s.terminated.as_ref())
                        .or_else(|| c.last_state.as_ref()?.terminated.as_ref())
                })
                .map(|ended| ContainerEnd {
                    reason: ended.reason.clone(),
                    exit_code: ended.exit_code,
                    at: ended.finished_at.as_ref().and_then(time),
                });
            let memory_limit = pod
                .spec
                .as_ref()?
                .containers
                .iter()
                .find(|c| c.name == "session")
                .and_then(|c| c.resources.as_ref()?.limits.as_ref()?.get("memory"))
                .map(|quantity| quantity.0.clone());
            let memory = memory_of(pod);
            Some(SessionPod {
                name: pod.metadata.name.clone().unwrap_or_default(),
                uid: pod.metadata.uid.clone(),
                resource_version: pod.metadata.resource_version.clone(),
                node: pod.spec.as_ref().and_then(|s| s.node_name.clone()),
                image,
                made,
                scheduled: condition("PodScheduled"),
                ready_to_start: condition("PodReadyToStartContainers"),
                container_started,
                container_ended,
                memory_limit,
                memory,
            })
        })
}

/// The session container's memory as its pod has it (ADR 39): what the spec asks for, what the kubelet has applied,
/// and how a resize between them stands.
fn memory_of(pod: &Pod) -> PodMemory {
    let bytes = |quantity: Option<&k8s_openapi::apimachinery::pkg::api::resource::Quantity>| {
        sloppod_contracts::storage_bytes(&quantity?.0)
    };
    let desired = pod
        .spec
        .as_ref()
        .and_then(|spec| spec.containers.iter().find(|c| c.name == "session"))
        .and_then(|c| bytes(c.resources.as_ref()?.limits.as_ref()?.get("memory")));
    let status = pod.status.as_ref();
    let allocated = status
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|statuses| statuses.iter().find(|c| c.name == "session"))
        .and_then(|c| bytes(c.resources.as_ref()?.limits.as_ref()?.get("memory")));
    let resize = status
        .and_then(|s| s.conditions.as_ref())
        .and_then(|conditions| {
            conditions.iter().find_map(|c| {
                if c.status != "True" {
                    return None;
                }
                let message = c.message.clone().unwrap_or_default();
                match (c.type_.as_str(), c.reason.as_deref()) {
                    ("PodResizePending", Some("Infeasible")) => Some(Resize::Infeasible(message)),
                    ("PodResizePending", _) => Some(Resize::Deferred(message)),
                    ("PodResizeInProgress", Some("Error")) => Some(Resize::Error(message)),
                    ("PodResizeInProgress", _) => Some(Resize::InProgress),
                    _ => None,
                }
            })
        });
    PodMemory {
        desired,
        allocated,
        resize,
    }
}

/// Where a session pod is and the memory it holds there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footprint {
    pub session: Uuid,
    /// The node it's bound to, once it is.
    pub node: Option<String>,
    pub memory: PodMemory,
    /// Neither being deleted nor ended.
    pub live: bool,
    /// When its deletion began, if it has.
    pub deleting_since: Option<chrono::DateTime<chrono::Utc>>,
}

impl Footprint {
    /// The memory the scheduler counts it as holding: the larger of what its spec asks for and what the kubelet has
    /// applied, so a pending growth holds its room.
    pub fn holds(&self) -> u64 {
        self.memory
            .desired
            .max(self.memory.allocated)
            .unwrap_or_default()
    }
}

fn footprint(pod: &Pod) -> Option<Footprint> {
    if matches!(
        pod.status.as_ref().and_then(|s| s.phase.as_deref()),
        Some("Succeeded" | "Failed")
    ) {
        return None;
    }
    Some(Footprint {
        session: session_of(pod)?,
        node: pod.spec.as_ref().and_then(|s| s.node_name.clone()),
        memory: memory_of(pod),
        live: is_live(pod),
        // The timestamp is when the grace runs out, set as the deletion is asked for.
        deleting_since: pod
            .metadata
            .deletion_timestamp
            .as_ref()
            .and_then(time)
            .map(|at| {
                at - chrono::Duration::seconds(
                    pod.metadata.deletion_grace_period_seconds.unwrap_or(0),
                )
            }),
    })
}

/// A Kubernetes time, which is to the second.
fn time(
    t: &k8s_openapi::apimachinery::pkg::apis::meta::v1::Time,
) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp(t.0.as_second(), 0)
}

/// What's known of a session's live pod.
#[derive(Debug, Clone, Default)]
pub struct SessionPod {
    /// Its name in the cluster.
    pub name: String,
    /// Its UID, which tells it from a pod that replaced it under the same name.
    pub uid: Option<String>,
    /// Its resourceVersion as the watch last saw it: what a delete conditional on its not having changed names.
    pub resource_version: Option<String>,
    /// The node it's bound to, once it is.
    pub node: Option<String>,
    pub image: String,
    pub made: Option<chrono::DateTime<chrono::Utc>>,
    /// When the scheduler bound it to a node.
    pub scheduled: Option<chrono::DateTime<chrono::Utc>>,
    /// When its volumes were mounted and its network set up, on clusters that say (`PodReadyToStartContainers`).
    pub ready_to_start: Option<chrono::DateTime<chrono::Utc>>,
    /// When its container last started.
    pub container_started: Option<chrono::DateTime<chrono::Utc>>,
    /// How its container last ended, if it has in this pod: the kubelet starts it again, and everything that ran in
    /// it is gone.
    pub container_ended: Option<ContainerEnd>,
    /// Its container's memory limit, as the pod spec has it (`4Gi`).
    pub memory_limit: Option<String>,
    /// Its container's memory, in bytes, and how a resize of it stands (ADR 39).
    pub memory: PodMemory,
}

/// A session container's memory as its pod has it (ADR 39), in bytes. Request and limit are kept equal, so the limit
/// stands for both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PodMemory {
    /// What the pod's spec asks for: what the last resize asked.
    pub desired: Option<u64>,
    /// What the kubelet has applied (`status.containerStatuses[].resources`).
    pub allocated: Option<u64>,
    /// A resize the kubelet hasn't finished, as its conditions say.
    pub resize: Option<Resize>,
}

impl PodMemory {
    /// Whether a resize is outstanding: asked and not yet applied, or a condition about one standing.
    pub fn resizing(&self) -> bool {
        self.resize.is_some() || (self.desired.is_some() && self.desired != self.allocated)
    }
}

/// How the kubelet says a pod's resize stands, from its `PodResizePending` and `PodResizeInProgress` conditions, with
/// the kubelet's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resize {
    /// Accepted and being applied.
    InProgress,
    /// Applying it failed; the kubelet tries again.
    Error(String),
    /// The node has no room now; the kubelet tries again by itself.
    Deferred(String),
    /// The node can never fit it.
    Infeasible(String),
}

/// How a pod's container ended, as the kubelet says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerEnd {
    /// `OOMKilled`, `Error`, `Completed`.
    pub reason: Option<String>,
    pub exit_code: i32,
    pub at: Option<chrono::DateTime<chrono::Utc>>,
}

fn is_live(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && !matches!(
            pod.status.as_ref().and_then(|s| s.phase.as_deref()),
            Some("Succeeded" | "Failed")
        )
}

/// Why the scheduler couldn't place a pod, from its `PodScheduled` condition, and since when; none for a pod that's
/// scheduled or not looked at yet.
fn unschedulable(pod: &Pod, now: k8s_openapi::jiff::Timestamp) -> Option<Unschedulable> {
    if !is_live(pod) {
        return None;
    }
    let condition = pod
        .status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == "PodScheduled")?;
    if condition.status != "False" || condition.reason.as_deref() != Some("Unschedulable") {
        return None;
    }
    let message = condition.message.clone().unwrap_or_default();
    let pending_for = condition
        .last_transition_time
        .as_ref()
        .and_then(|since| std::time::Duration::try_from(now.duration_since(since.0)).ok())
        .unwrap_or_default();
    Some(Unschedulable {
        session_id: session_of(pod)?.to_string(),
        short_of: short_of(&message),
        message,
        pending_for,
    })
}

/// What the scheduler says there isn't enough of: each `Insufficient <resource>` in its message, e.g. `0/4 nodes are
/// available: 2 Insufficient cpu, 4 Insufficient memory.`
fn short_of(message: &str) -> Vec<String> {
    let mut resources: Vec<String> = Vec::new();
    for part in message.split("Insufficient ").skip(1) {
        let resource: String = part
            .chars()
            .take_while(|c| !matches!(c, ',' | '.' | ' ' | ';'))
            .collect();
        if !resource.is_empty() && !resources.contains(&resource) {
            resources.push(resource);
        }
    }
    resources
}

impl PodIndex {
    pub fn start(client: kube::Client, namespace: &str) -> Self {
        let api: Api<Pod> = Api::namespaced(client, namespace);
        let (store, writer) = reflector::store();
        let stream = reflector::reflector(
            writer,
            watcher(api, watcher::Config::default().labels(SESSION_LABEL)),
        )
        .default_backoff()
        .applied_objects();
        tokio::spawn(async move {
            futures::pin_mut!(stream);
            while let Some(event) = stream.next().await {
                if let Err(e) = event {
                    tracing::warn!(error = %e, "session pod watch");
                }
            }
        });
        let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let (store, ready) = (store.clone(), ready.clone());
            tokio::spawn(async move {
                if store.wait_until_ready().await.is_ok() {
                    ready.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
        Self { store, ready }
    }

    /// The image the session's live pod runs, if it has one.
    pub fn session_image(&self, session: Uuid) -> Option<String> {
        self.session_pod(session).map(|pod| pod.image)
    }

    /// The session's live pod, if it has one.
    pub fn session_pod(&self, session: Uuid) -> Option<SessionPod> {
        session_pod(&self.store.state(), session)
    }

    /// Whether any session pod, live or not, has or had `ip`, which keeps session pods off the user API as defence in
    /// depth. Which session a request comes from is never told by its IP, but by its pod's token (#196).
    pub fn is_session_ip(&self, ip: &str) -> bool {
        any_with_ip(&self.store.state(), ip)
    }

    /// Whether the session has a pod, live or still terminating: one being deleted holds its room until it's gone.
    pub fn has_pod(&self, session: Uuid) -> bool {
        has_pod(
            &self.store.state(),
            session,
            self.ready.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// The session pods the scheduler can't place, and why.
    pub fn unschedulable(&self) -> Vec<Unschedulable> {
        let now = k8s_openapi::jiff::Timestamp::now();
        self.store
            .state()
            .iter()
            .filter_map(|pod| unschedulable(pod, now))
            .collect()
    }

    /// Every session pod's node and memory, live or on its way out: what making room counts (`room::check`).
    pub fn footprints(&self) -> Vec<Footprint> {
        self.store
            .state()
            .iter()
            .filter_map(|pod| footprint(pod))
            .collect()
    }

    pub fn session_for_pod(&self, name: &str) -> Option<Uuid> {
        self.store
            .state()
            .iter()
            .find(|pod| pod.metadata.name.as_deref() == Some(name))
            .and_then(|pod| session_of(pod))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use k8s_openapi::api::core::v1::PodStatus;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};

    use super::*;

    const IP: &str = "10.0.0.1";

    fn pod(session: Uuid, phase: &str, ip: &str) -> Arc<Pod> {
        Arc::new(Pod {
            metadata: ObjectMeta {
                labels: Some(BTreeMap::from([(
                    SESSION_LABEL.to_owned(),
                    session.to_string(),
                )])),
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: Some(phase.into()),
                pod_ip: Some(ip.into()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn with_image(pod: Arc<Pod>, image: &str) -> Arc<Pod> {
        let mut pod = (*pod).clone();
        pod.spec = Some(k8s_openapi::api::core::v1::PodSpec {
            containers: vec![k8s_openapi::api::core::v1::Container {
                name: "session".into(),
                image: Some(image.into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        Arc::new(pod)
    }

    #[test]
    fn a_session_runs_its_live_pods_image() {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let old = with_image(deleting(pod(a, "Running", IP)), "session:old");
        let new = with_image(pod(a, "Running", IP), "session:new");
        let image = |pods: &[Arc<Pod>], session| session_pod(pods, session).map(|pod| pod.image);
        assert_eq!(
            image(&[old.clone(), new.clone()], a).as_deref(),
            Some("session:new")
        );
        assert_eq!(image(&[old], a), None);
        assert_eq!(image(&[with_image(pod(b, "Running", IP), "x")], a), None);
        // And when it was made.
        let mut made = (*new).clone();
        made.metadata.creation_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(1_800_000_000).unwrap(),
        ));
        assert_eq!(
            session_pod(&[Arc::new(made)], a)
                .and_then(|pod| pod.made)
                .map(|t| t.timestamp()),
            Some(1_800_000_000)
        );
    }

    #[test]
    fn a_session_pod_says_how_its_container_last_ended_and_its_memory_limit() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
            ResourceRequirements,
        };
        use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

        let a = Uuid::now_v7();
        let at = |second| {
            Some(Time(
                k8s_openapi::jiff::Timestamp::from_second(second).unwrap(),
            ))
        };
        let oom = ContainerState {
            terminated: Some(ContainerStateTerminated {
                reason: Some("OOMKilled".into()),
                exit_code: 137,
                finished_at: at(1_800_000_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let running = ContainerState {
            running: Some(ContainerStateRunning {
                started_at: at(1_800_000_010),
            }),
            ..Default::default()
        };
        let with = |state: ContainerState, last: Option<ContainerState>| {
            let mut pod = (*with_image(pod(a, "Running", IP), "session:new")).clone();
            pod.spec.as_mut().unwrap().containers[0].resources = Some(ResourceRequirements {
                limits: Some(BTreeMap::from([("memory".into(), Quantity("4Gi".into()))])),
                ..Default::default()
            });
            pod.status.as_mut().unwrap().container_statuses = Some(vec![ContainerStatus {
                name: "session".into(),
                state: Some(state),
                last_state: last,
                ..Default::default()
            }]);
            session_pod(&[Arc::new(pod)], a).unwrap()
        };
        let ended = Some(ContainerEnd {
            reason: Some("OOMKilled".into()),
            exit_code: 137,
            at: chrono::DateTime::from_timestamp(1_800_000_000, 0),
        });

        // Started again after it was killed.
        let again = with(running.clone(), Some(oom.clone()));
        assert_eq!(again.container_ended, ended);
        assert_eq!(again.memory_limit.as_deref(), Some("4Gi"));
        // Killed, and not seen to start again yet.
        assert_eq!(with(oom, None).container_ended, ended);
        // Never ended.
        assert_eq!(with(running, None).container_ended, None);
    }

    fn deleting(pod: Arc<Pod>) -> Arc<Pod> {
        let mut pod = (*pod).clone();
        pod.metadata.deletion_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::now()));
        Arc::new(pod)
    }

    fn unscheduled(session: Uuid, reason: &str, message: &str, since: i64) -> Arc<Pod> {
        let mut pod = (*pod(session, "Pending", "")).clone();
        pod.status.as_mut().unwrap().conditions =
            Some(vec![k8s_openapi::api::core::v1::PodCondition {
                type_: "PodScheduled".into(),
                status: "False".into(),
                reason: Some(reason.into()),
                message: Some(message.into()),
                last_transition_time: Some(Time(
                    k8s_openapi::jiff::Timestamp::from_second(since).unwrap(),
                )),
                ..Default::default()
            }]);
        Arc::new(pod)
    }

    #[test]
    fn a_pod_the_scheduler_cant_place_says_why_and_whether_its_room() {
        let a = Uuid::now_v7();
        let now = k8s_openapi::jiff::Timestamp::from_second(1_800_000_120).unwrap();
        let memory = unscheduled(
            a,
            "Unschedulable",
            "0/4 nodes are available: 4 Insufficient memory. preemption: 0/4 nodes are available: 4 No preemption victims found for incoming pod.",
            1_800_000_000,
        );
        let found = unschedulable(&memory, now).unwrap();
        assert_eq!(found.session_id, a.to_string());
        assert_eq!(found.short_of, ["memory"]);
        assert_eq!(found.pending_for, std::time::Duration::from_secs(120));

        let both = unscheduled(
            a,
            "Unschedulable",
            "0/4 nodes are available: 2 Insufficient cpu, 4 Insufficient memory.",
            1_800_000_000,
        );
        assert_eq!(
            unschedulable(&both, now).unwrap().short_of,
            ["cpu", "memory"]
        );

        // Unschedulable for another reason: no room is missing.
        let taint = unscheduled(
            a,
            "Unschedulable",
            "0/4 nodes are available: 4 node(s) had untolerated taint {dedicated: gpu}.",
            1_800_000_000,
        );
        assert!(unschedulable(&taint, now).unwrap().short_of.is_empty());

        // Scheduled, or waiting on something else than the scheduler, or gone: not unschedulable.
        assert!(unschedulable(&pod(a, "Running", IP), now).is_none());
        let gated = unscheduled(a, "SchedulingGated", "waiting", 1_800_000_000);
        assert!(unschedulable(&gated, now).is_none());
        assert!(unschedulable(&deleting(memory), now).is_none());
    }

    #[test]
    fn a_session_has_a_pod_while_it_is_terminating_and_until_the_watch_has_listed_them() {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let terminating = deleting(pod(a, "Running", IP));
        assert!(has_pod(std::slice::from_ref(&terminating), a, true));
        assert!(!has_pod(&[pod(a, "Succeeded", IP)], a, true));
        assert!(!has_pod(std::slice::from_ref(&terminating), b, true));
        // Before the first list, an empty store says nothing.
        assert!(has_pod(&[], b, false));
    }

    #[test]
    fn any_session_pod_keeps_its_ip_off_the_user_api() {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        // Ambiguous, finished or deleting: still a session's IP, so not a user's.
        assert!(any_with_ip(
            &[pod(a, "Running", IP), pod(b, "Running", IP)],
            IP
        ));
        assert!(any_with_ip(&[pod(a, "Failed", IP)], IP));
        assert!(any_with_ip(&[deleting(pod(a, "Running", IP))], IP));
        assert!(!any_with_ip(&[pod(a, "Running", "10.0.0.2")], IP));
    }

    #[test]
    fn reads_a_pod_s_memory_and_how_its_resize_stands() {
        let pod = |status: serde_json::Value| -> Pod {
            serde_json::from_value(serde_json::json!({
                "metadata": {"name": "p"},
                "spec": {"containers": [{
                    "name": "session",
                    "resources": {"limits": {"memory": "2Gi"}, "requests": {"memory": "2Gi"}},
                }]},
                "status": status,
            }))
            .unwrap()
        };
        let applied = |memory: &str| {
            serde_json::json!([{
                "name": "session", "image": "i", "imageID": "", "ready": true, "restartCount": 0,
                "resources": {"limits": {"memory": memory}},
            }])
        };
        let done = memory_of(&pod(
            serde_json::json!({"containerStatuses": applied("2Gi")}),
        ));
        assert_eq!(done.desired, Some(2 << 30));
        assert_eq!(done.allocated, Some(2 << 30));
        assert!(!done.resizing());
        let asked = memory_of(&pod(
            serde_json::json!({"containerStatuses": applied("1Gi")}),
        ));
        assert!(asked.resizing());
        assert_eq!(asked.resize, None);
        for (kind, reason, expected) in [
            ("PodResizePending", "Deferred", Resize::Deferred("m".into())),
            (
                "PodResizePending",
                "Infeasible",
                Resize::Infeasible("m".into()),
            ),
            ("PodResizeInProgress", "Error", Resize::Error("m".into())),
        ] {
            let pending = memory_of(&pod(serde_json::json!({
                "containerStatuses": applied("1Gi"),
                "conditions": [{"type": kind, "status": "True", "reason": reason, "message": "m"}],
            })));
            assert_eq!(pending.resize, Some(expected));
        }
        let in_progress = memory_of(&pod(serde_json::json!({
            "containerStatuses": applied("1Gi"),
            "conditions": [{"type": "PodResizeInProgress", "status": "True"}],
        })));
        assert_eq!(in_progress.resize, Some(Resize::InProgress));
    }
}
