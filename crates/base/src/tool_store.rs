//! The tool store's installer as a Kubernetes Job (ADR 12): the only pod that mounts the store read-write, with the
//! store as mise's `installs` and its own download cache, at the paths a session pod has them, so what mise writes
//! (the rust toolchains' links into `CARGO_HOME` among it) points where a session looks.

use std::time::Duration;

use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::api::{Api, DeleteParams, ListParams, LogParams, PostParams};
use serde_json::json;
use sloppod_contracts::{Error, InstallerToken, Result};
use sloppod_protocol::tool_store::{INSTALL_COMMAND, JOB_ENV, RUSTUP_DIR};

use crate::placement::{WORKDIR, home_dir};

/// How long an installer may run before it's stopped: a cold rust toolchain with its components is the longest.
pub const DEADLINE: Duration = Duration::from_secs(30 * 60);
/// How often the runtime looks whether it's done.
const POLL: Duration = Duration::from_secs(3);
/// The key of the installer's token in its Secret.
const TOKEN_KEY: &str = "token";
/// The label the installer's pods have, apart from session pods.
pub const COMPONENT: &str = "sloppod-tool-installer";

/// Where the tool store and the installer's download cache are, and what runs the installer.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The store's claim (ReadWriteMany): sessions mount it read-only, the installer read-write.
    pub claim: String,
    /// The installer's own download cache.
    pub cache_claim: String,
    /// The session image, which has mise and the installer (`sloppod-supervisor install-tools`).
    pub image: String,
    pub pull_policy: String,
    /// The account installer pods run as: the sessions', which has no permissions.
    pub service_account: String,
}

/// mise's data directory in a session pod, and in the installer's: the store is its `installs`.
pub fn mise_data_dir() -> String {
    format!("{}/.local/share/mise", home_dir(WORKDIR))
}

/// Where the store is mounted: mise's `installs`.
pub fn store_path() -> String {
    format!("{}/installs", mise_data_dir())
}

/// The installer's Job for `job` (its JSON), named `name`. With `token_secret`, mise's GitHub calls carry the token in
/// that Secret (`GITHUB_TOKEN`), which the Job's spec names rather than holds.
pub fn job_spec(
    name: &str,
    settings: &Settings,
    job: &str,
    token_secret: Option<&str>,
) -> serde_json::Value {
    let home = home_dir(WORKDIR);
    let store = store_path();
    let cache = format!("{home}/.cache/mise");
    let labels = json!({"app.kubernetes.io/component": COMPONENT});
    let env = [
        ("HOME", home.clone()),
        ("MISE_DATA_DIR", mise_data_dir()),
        ("MISE_CACHE_DIR", cache.clone()),
        ("RUSTUP_HOME", format!("{store}/{RUSTUP_DIR}")),
        // Where a session's is, so the store's rust links point where a session's mise looks.
        ("CARGO_HOME", format!("{home}/.cargo")),
        (JOB_ENV, job.to_owned()),
    ]
    .map(|(name, value)| json!({"name": name, "value": value}));
    let env: Vec<serde_json::Value> = env
        .into_iter()
        .chain(token_secret.map(|secret| {
            json!({
                "name": "GITHUB_TOKEN",
                "valueFrom": {"secretKeyRef": {"name": secret, "key": TOKEN_KEY}},
            })
        }))
        .collect();
    let (mounts, volumes) = mounts(&[
        (
            "store",
            json!({"persistentVolumeClaim": {"claimName": settings.claim}}),
            store,
        ),
        (
            "cache",
            json!({"persistentVolumeClaim": {"claimName": settings.cache_claim}}),
            cache,
        ),
    ]);
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": name, "labels": labels},
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": DEADLINE.as_secs(),
            // The runtime deletes it once it has read the answer; this is for one whose runtime went away meanwhile.
            "ttlSecondsAfterFinished": 3600,
            "template": {
                "metadata": {"labels": labels},
                "spec": {
                    "restartPolicy": "Never",
                    "serviceAccountName": settings.service_account,
                    "automountServiceAccountToken": false,
                    "enableServiceLinks": false,
                    "securityContext": {
                        "runAsUser": 1000,
                        "runAsGroup": 1000,
                        "fsGroup": 1000,
                        "fsGroupChangePolicy": "OnRootMismatch",
                        "runAsNonRoot": true,
                        "seccompProfile": {"type": "RuntimeDefault"},
                    },
                    "containers": [{
                        "name": "installer",
                        "image": settings.image,
                        "imagePullPolicy": settings.pull_policy,
                        // After the image's entrypoint, `tini -- sloppod-supervisor`.
                        "args": [INSTALL_COMMAND],
                        "env": env,
                        "resources": {
                            "requests": {"cpu": "250m", "memory": "512Mi"},
                            "limits": {"memory": "2Gi"},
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
        },
    })
}

/// The installer's volume mounts and volumes: each of `claims` (name, volume source, path), and a writable `emptyDir`
/// at `WORKDIR` and at every directory between it and a claim's path. The container runtime makes a missing directory
/// above a mount point as root, which the installer (UID 1000) can't write in, and mise and what it runs write all
/// over `HOME`: rustup its `CARGO_HOME`, sigstore its trust root under `~/.cache`, mise its state under `~/.local`.
/// So no directory from `WORKDIR` down to a mount point is left to the container runtime. It mounts parents first,
/// so each claim lands inside the directories above it.
fn mounts(
    claims: &[(&str, serde_json::Value, String)],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut dirs = std::collections::BTreeSet::from([WORKDIR.to_owned()]);
    for (_, _, path) in claims {
        let mut dir = std::path::Path::new(path).parent();
        while let Some(d) = dir.filter(|d| d.starts_with(WORKDIR)) {
            dirs.insert(d.display().to_string());
            dir = d.parent();
        }
    }
    let mut mounts = Vec::new();
    let mut volumes = Vec::new();
    let claimed = |dir: &str| claims.iter().any(|(_, _, path)| path == dir);
    for (i, dir) in dirs.iter().filter(|d| !claimed(d)).enumerate() {
        let name = format!("dir-{i}");
        mounts.push(json!({"name": name, "mountPath": dir}));
        volumes.push(json!({"name": name, "emptyDir": {}}));
    }
    for (name, source, path) in claims {
        mounts.push(json!({"name": name, "mountPath": path}));
        let mut volume = source.clone();
        volume["name"] = json!(name);
        volumes.push(volume);
    }
    (mounts, volumes)
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::new(e.to_string())
}

/// Runs installers as Jobs in the sessions' namespace.
pub struct Installer {
    settings: Settings,
    jobs: Api<Job>,
    pods: Api<Pod>,
    secrets: Api<Secret>,
}

impl Installer {
    pub fn new(client: kube::Client, namespace: &str, settings: Settings) -> Self {
        Self {
            settings,
            jobs: Api::namespaced(client.clone(), namespace),
            pods: Api::namespaced(client.clone(), namespace),
            secrets: Api::namespaced(client, namespace),
        }
    }

    /// The store's claim, which session pods mount read-only.
    pub fn claim(&self) -> &str {
        &self.settings.claim
    }

    /// Runs one installer on `job`, with the token `github_token` gives for mise's GitHub calls, and gives its log once it has
    /// finished. The caller holds the store's lock, but an installer an earlier runtime started can outlive that
    /// runtime and its lock, so the installers left over are waited out first; and this one's pod is gone before it
    /// returns, so the lock outlives it.
    pub async fn run(&self, job: &str, github_token: InstallerToken<'_>) -> Result<String> {
        self.settle().await?;
        let github_token = github_token.await;
        let github_token = github_token.as_deref();
        let name = format!(
            "sloppod-tool-install-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let spec: Job = serde_json::from_value(job_spec(
            &name,
            &self.settings,
            job,
            github_token.map(|_| name.as_str()),
        ))
        .map_err(err)?;
        let created = self
            .jobs
            .create(&PostParams::default(), &spec)
            .await
            .map_err(err)?;
        if let Some(token) = github_token {
            // Owned by the Job, so it goes when the Job is deleted, here or by its TTL. Until it's there the Job's pod
            // waits for it.
            let created = token_secret(&name, &created, token)
                .and_then(|secret| serde_json::from_value::<Secret>(secret).map_err(err));
            let created = match created {
                Ok(secret) => self
                    .secrets
                    .create(&PostParams::default(), &secret)
                    .await
                    .map_err(err),
                Err(e) => Err(e),
            };
            if let Err(e) = created {
                if let Err(e) = self.jobs.delete(&name, &DeleteParams::foreground()).await {
                    tracing::warn!(job = %name, error = %e, "deleting a tool installer without its token");
                }
                return Err(err(format!("the tool installer's GitHub token: {e}")));
            }
        }
        let result = self.wait(&name).await;
        if let Err(e) = self.settle().await {
            tracing::warn!(job = %name, error = %e, "waiting for a tool installer to stop");
        }
        result
    }

    /// Waits until no installer runs: deletes each installer Job that has finished (its deadline stops one that
    /// doesn't), with its pod, and waits for their pods to be gone.
    async fn settle(&self) -> Result<()> {
        let selector =
            ListParams::default().labels(&format!("app.kubernetes.io/component={COMPONENT}"));
        let started = tokio::time::Instant::now();
        loop {
            let jobs = self.jobs.list(&selector).await.map_err(err)?;
            let mut running = false;
            for job in &jobs.items {
                if !finished(job) {
                    running = true;
                    continue;
                }
                let Some(name) = &job.metadata.name else {
                    continue;
                };
                if job.metadata.deletion_timestamp.is_none() {
                    match self.jobs.delete(name, &DeleteParams::foreground()).await {
                        Ok(_) => {}
                        Err(kube::Error::Api(e)) if e.code == 404 => {}
                        Err(e) => return Err(err(e)),
                    }
                }
            }
            let pods = self.pods.list(&selector).await.map_err(err)?;
            if !running && pods.items.is_empty() {
                return Ok(());
            }
            if started.elapsed() > DEADLINE + Duration::from_secs(5 * 60) {
                return Err(err("an earlier tool installer is still running"));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn wait(&self, name: &str) -> Result<String> {
        let started = tokio::time::Instant::now();
        let succeeded = loop {
            let status = self
                .jobs
                .get(name)
                .await
                .map_err(err)?
                .status
                .unwrap_or_default();
            if status.succeeded.unwrap_or(0) > 0 {
                break true;
            }
            if status.failed.unwrap_or(0) > 0 {
                break false;
            }
            if started.elapsed() > DEADLINE + Duration::from_secs(60) {
                return Err(err(format!("the tool installer {name} didn't finish")));
            }
            tokio::time::sleep(POLL).await;
        };
        let pods = self
            .pods
            .list(&ListParams::default().labels(&format!("batch.kubernetes.io/job-name={name}")))
            .await
            .map_err(err)?;
        let Some(pod) = pods.items.first().and_then(|p| p.metadata.name.clone()) else {
            return Err(err(format!("the tool installer {name} has no pod to read")));
        };
        let log = self
            .pods
            .logs(&pod, &LogParams::default())
            .await
            .map_err(err)?;
        if succeeded {
            return Ok(log);
        }
        let tail: Vec<&str> = log.lines().rev().take(20).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        Err(err(format!(
            "the tool installer failed:\n{}",
            tail.join("\n")
        )))
    }
}

/// The Secret named `name` that holds an installer's `token`, owned by its `job`.
fn token_secret(name: &str, job: &Job, token: &str) -> Result<serde_json::Value> {
    let uid = job
        .metadata
        .uid
        .as_deref()
        .ok_or_else(|| err(format!("the tool installer {name} has no uid")))?;
    Ok(json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": name,
            "labels": {"app.kubernetes.io/component": COMPONENT},
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "Job", "name": name, "uid": uid}],
        },
        "type": "Opaque",
        "stringData": {TOKEN_KEY: token},
    }))
}

/// Whether an installer Job has finished, either way.
fn finished(job: &Job) -> bool {
    let status = job.status.clone().unwrap_or_default();
    status.succeeded.unwrap_or(0) > 0
        || status.failed.unwrap_or(0) > 0
        || status
            .conditions
            .unwrap_or_default()
            .iter()
            .any(|c| (c.type_ == "Complete" || c.type_ == "Failed") && c.status == "True")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            claim: "sloppod-tool-store".into(),
            cache_claim: "sloppod-tool-store-cache".into(),
            image: "session:1".into(),
            pull_policy: "IfNotPresent".into(),
            service_account: "sloppod-session".into(),
        }
    }

    #[test]
    fn a_job_has_finished_once_it_succeeded_failed_or_ran_out_of_time() {
        let job = |status: serde_json::Value| -> Job {
            serde_json::from_value(json!({"metadata": {"name": "j"}, "status": status})).unwrap()
        };
        assert!(!finished(&job(json!({"active": 1}))));
        assert!(finished(&job(json!({"succeeded": 1}))));
        assert!(finished(&job(json!({"failed": 1}))));
        assert!(finished(&job(
            json!({"conditions": [{"type": "Failed", "status": "True", "reason": "DeadlineExceeded"}]})
        )));
    }

    #[test]
    fn the_installer_alone_mounts_the_store_read_write_where_sessions_have_mises_installs() {
        let spec = job_spec(
            "sloppod-tool-install-x",
            &settings(),
            r#"{"tools":[]}"#,
            None,
        );
        let job: Job = serde_json::from_value(spec.clone()).expect("a valid Job");
        let pod = job.spec.unwrap().template.spec.unwrap();
        let container = &pod.containers[0];
        let mounts = container.volume_mounts.as_ref().unwrap();
        let store = mounts.iter().find(|m| m.name == "store").unwrap();
        assert_eq!(
            store.mount_path,
            "/workspace/home/.local/share/mise/installs"
        );
        assert_ne!(
            store.read_only,
            Some(true),
            "the installer writes the store"
        );
        let volumes = pod.volumes.unwrap();
        let claim = |name: &str| {
            volumes
                .iter()
                .find(|v| v.name == name)
                .and_then(|v| v.persistent_volume_claim.as_ref())
                .map(|c| c.claim_name.clone())
        };
        assert_eq!(claim("store").as_deref(), Some("sloppod-tool-store"));
        assert_eq!(claim("cache").as_deref(), Some("sloppod-tool-store-cache"));
        // No directory from the workdir down to a mount point is one the container runtime makes as root: each is a
        // writable mount of its own. HOME among them, where rustup makes `.cargo`, and `~/.cache`, where sigstore
        // keeps its trust root for mise's provenance checks; both failed for every install while they weren't.
        let writable = |dir: &str| {
            mounts.iter().any(|m| {
                m.mount_path == dir
                    && m.read_only != Some(true)
                    && volumes.iter().any(|v| {
                        v.name == m.name
                            && (v.empty_dir.is_some() || v.persistent_volume_claim.is_some())
                    })
            })
        };
        for dir in [
            "/workspace",
            "/workspace/home",
            "/workspace/home/.cache",
            "/workspace/home/.local",
            "/workspace/home/.local/share",
            "/workspace/home/.local/share/mise",
        ] {
            assert!(writable(dir), "{dir} is a writable mount of its own");
        }
        for mount in mounts {
            let above = std::path::Path::new(&mount.mount_path).ancestors().skip(1);
            for dir in above.take_while(|d| d.starts_with(WORKDIR)) {
                let dir = dir.display().to_string();
                assert!(
                    writable(&dir),
                    "{dir}, above {}, is writable",
                    mount.mount_path
                );
            }
        }
        let names: std::collections::HashSet<&str> =
            volumes.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names.len(), volumes.len(), "volume names are unique");
        assert_eq!(mounts.len(), volumes.len(), "every volume is mounted once");
        let env: Vec<(String, String)> = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.clone(), e.value.clone().unwrap_or_default()))
            .collect();
        for wanted in [
            ("MISE_DATA_DIR", "/workspace/home/.local/share/mise"),
            (
                "RUSTUP_HOME",
                "/workspace/home/.local/share/mise/installs/.rustup",
            ),
            ("CARGO_HOME", "/workspace/home/.cargo"),
            (JOB_ENV, r#"{"tools":[]}"#),
        ] {
            assert!(
                env.contains(&(wanted.0.into(), wanted.1.into())),
                "{wanted:?} in {env:?}"
            );
        }
        assert_eq!(
            container.args.as_deref(),
            Some(&[INSTALL_COMMAND.to_owned()][..])
        );
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.restart_policy.as_deref(), Some("Never"));
        assert!(
            !env.iter().any(|(name, _)| name == "GITHUB_TOKEN"),
            "no token without one"
        );
    }

    #[test]
    fn the_installers_token_is_in_a_secret_its_job_owns_not_in_the_job() {
        let name = "sloppod-tool-install-x";
        let spec = job_spec(name, &settings(), r#"{"tools":[]}"#, Some(name));
        let job: Job = serde_json::from_value(spec).expect("a valid Job");
        let pod = job.spec.unwrap().template.spec.unwrap();
        let token = pod.containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == "GITHUB_TOKEN")
            .expect("mise's GitHub token");
        assert_eq!(token.value, None, "the Job holds no token");
        let from = token
            .value_from
            .as_ref()
            .and_then(|v| v.secret_key_ref.as_ref())
            .unwrap();
        assert_eq!((from.name.as_str(), from.key.as_str()), (name, TOKEN_KEY));

        let created: Job =
            serde_json::from_value(json!({"metadata": {"name": name, "uid": "u-1"}})).unwrap();
        let secret: Secret =
            serde_json::from_value(token_secret(name, &created, "ghs_abc").unwrap()).unwrap();
        assert_eq!(secret.metadata.name.as_deref(), Some(name));
        assert_eq!(
            secret
                .string_data
                .unwrap()
                .get(TOKEN_KEY)
                .map(String::as_str),
            Some("ghs_abc")
        );
        let owner = &secret.metadata.owner_references.unwrap()[0];
        assert_eq!(
            (owner.kind.as_str(), owner.name.as_str(), owner.uid.as_str()),
            ("Job", name, "u-1")
        );
        let unsaved: Job = serde_json::from_value(json!({"metadata": {"name": name}})).unwrap();
        assert!(token_secret(name, &unsaved, "ghs_abc").is_err());
    }
}
