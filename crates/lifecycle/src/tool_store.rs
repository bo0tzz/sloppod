//! The tool store (ADR 12): answering a session's `InstallTools`. The runtime reads the session's `mise.toml` only for
//! the tools it names and its `mise.lock` only for the versions and downloads it locks, refuses what the store doesn't
//! take, and has the installer lock the rest itself and install what the session's lock agrees with. Installs into the
//! store run one at a time across the runtime's replicas, under one lock for the whole store: every install rewrites
//! mise's store-wide `.mise-installs.toml`.

use sloppod_base::locks::Locks;
use sloppod_contracts::PlacementBackend;
use sloppod_protocol::tool_store::{
    self, ANSWER_PREFIX, BACKENDS, InstallJob, InstallRequest, RUST, Refusal, ToolOutcome, Wanted,
};
use sqlx::PgPool;

/// The ADR 38 lock every install into the store holds.
pub const LOCK_KEY: &str = "sloppod.tool_store";

/// What the installer is to do for a request, and the tools refused before it.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub job: InstallJob,
    pub refused: Vec<ToolOutcome>,
}

/// Reads a session's request into the installer's job. Nothing of the session's files but the tools' names, the
/// versions its lock resolved them to and those versions' downloads goes to the installer: not its settings, not tool
/// options, not its lock to install from.
pub fn plan(request: &InstallRequest) -> Result<Plan, String> {
    if !request
        .platform
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(format!("{:?} isn't a platform", request.platform));
    }
    let config: toml::Table =
        toml::from_str(&request.mise_toml).map_err(|e| format!("mise.toml doesn't parse: {e}"))?;
    let lock = tool_store::lock_entries(&request.mise_lock, &request.platform)?;
    let tools = match config.get("tools") {
        Some(toml::Value::Table(tools)) => tools.clone(),
        Some(_) => return Err("mise.toml's `tools` isn't a table".to_owned()),
        None => toml::Table::new(),
    };
    let mut plan = Plan {
        job: InstallJob {
            platform: request.platform.clone(),
            tools: Vec::new(),
            rust_components: Vec::new(),
            rust_targets: Vec::new(),
        },
        refused: Vec::new(),
    };
    for (tool, value) in &tools {
        let refuse = |version: Option<&str>, reason, detail: String| {
            ToolOutcome::refused(tool, version, reason, detail)
        };
        if let Some(kind) = tool_store::backend_kind(tool)
            && !BACKENDS.contains(&kind)
        {
            plan.refused
                .push(refuse(None, Refusal::Unsupported, unsupported(kind)));
            continue;
        }
        let Some(entries) = lock.get(tool).filter(|e| !e.is_empty()) else {
            plan.refused.push(refuse(
                None,
                Refusal::NotLocked,
                "the session's mise.lock has no entry for it; lock it with `mise lock`".to_owned(),
            ));
            continue;
        };
        for raw in entries {
            let version = Some(raw.version.as_str());
            let Some(entry) = raw.entry() else {
                plan.refused.push(refuse(
                    version,
                    Refusal::NotLocked,
                    "its mise.lock entry names no backend; lock it again with a newer mise"
                        .to_owned(),
                ));
                continue;
            };
            if !tool_store::supported_backend(&entry.backend) {
                let kind = tool_store::backend_kind(&entry.backend).unwrap_or(&entry.backend);
                plan.refused
                    .push(refuse(version, Refusal::Unsupported, unsupported(kind)));
            } else if !tool_store::plain_version(&entry.version) {
                plan.refused.push(refuse(
                    version,
                    Refusal::Unsupported,
                    "its locked version isn't a plain version".to_owned(),
                ));
            } else if has_options(value) || entry.options.is_some() {
                plan.refused.push(refuse(
                    version,
                    Refusal::Unsupported,
                    "it has tool options, which change the build mise installs but not where: the store holds \
                     only each version's build without options, so it installs into the session's own volume"
                        .to_owned(),
                ));
            } else if entry.backend != RUST && entry.url.is_none() {
                plan.refused.push(refuse(
                    version,
                    Refusal::NotLocked,
                    format!(
                        "the session's mise.lock has no download for {} for it; lock it with `mise lock --platform {}`",
                        request.platform, request.platform
                    ),
                ));
            } else {
                plan.job.tools.push(Wanted {
                    tool: tool.clone(),
                    entry,
                });
            }
        }
    }
    if plan.job.tools.iter().any(|w| w.entry.backend == RUST)
        && let Some(toolchain) = &request.rust_toolchain
    {
        match rust_extras(toolchain) {
            Ok((components, targets)) => {
                plan.job.rust_components = components;
                plan.job.rust_targets = targets;
            }
            Err(e) => {
                let (rust, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut plan.job.tools)
                    .into_iter()
                    .partition(|w| w.entry.backend == RUST);
                plan.job.tools = rest;
                plan.refused.extend(rust.into_iter().map(|w| {
                    ToolOutcome::refused(
                        &w.tool,
                        Some(&w.entry.version),
                        Refusal::Unsupported,
                        e.clone(),
                    )
                }));
            }
        }
    }
    Ok(plan)
}

fn unsupported(kind: &str) -> String {
    format!("{kind} tools aren't in the tool store yet; they install into the session's own volume")
}

/// Whether a `mise.toml` tool asks for options (`{ version = "1", bin = "x" }`), which the store doesn't take.
fn has_options(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(t) => t.keys().any(|k| k != "version"),
        toml::Value::Array(a) => a.iter().any(has_options),
        _ => false,
    }
}

/// The components and targets a `rust-toolchain.toml` lists.
fn rust_extras(toolchain: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let toolchain: toml::Table =
        toml::from_str(toolchain).map_err(|e| format!("rust-toolchain.toml doesn't parse: {e}"))?;
    let list = |key: &str| -> Result<Vec<String>, String> {
        let Some(names) = toolchain.get("toolchain").and_then(|t| t.get(key)) else {
            return Ok(Vec::new());
        };
        let names = names
            .as_array()
            .ok_or_else(|| format!("rust-toolchain.toml's {key} isn't a list"))?;
        names
            .iter()
            .map(|n| {
                n.as_str()
                    .filter(|n| {
                        n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                            && n.chars()
                                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                    })
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        format!("rust-toolchain.toml lists {n} in its {key}, which isn't a name")
                    })
            })
            .collect()
    };
    Ok((list("components")?, list("targets")?))
}

/// Answers a session's request: what came of each tool it names.
pub async fn install(
    locks: &Locks,
    db: &PgPool,
    placement: &dyn PlacementBackend,
    request: &InstallRequest,
) -> Result<Vec<ToolOutcome>, String> {
    let Plan { job, mut refused } = plan(request)?;
    if job.tools.is_empty() {
        return Ok(refused);
    }
    let job = serde_json::to_string(&job).map_err(|e| e.to_string())?;
    let log = {
        let _store = locks
            .lock(db, LOCK_KEY)
            .await
            .map_err(|e| format!("waiting for the tool store: {e}"))?;
        placement
            .run_installer(&job)
            .await
            .map_err(|e| e.to_string())?
    };
    let answer = log
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(ANSWER_PREFIX))
        .ok_or("the tool installer gave no answer")?;
    let installed: Vec<ToolOutcome> = serde_json::from_str(answer)
        .map_err(|e| format!("the tool installer's answer doesn't read: {e}"))?;
    refused.extend(installed);
    Ok(refused)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use sloppod_contracts::{Manifest, PlacementSpec, Result as ContractResult};
    use sloppod_protocol::tool_store::{LockEntry, ToolResult};

    use super::*;

    const LOCK: &str = r#"
[[tools.jq]]
version = "1.7.1"
backend = "aqua:jqlang/jq"
[tools.jq."platforms.linux-x64"]
checksum = "sha256:aaa"
url = "https://example.com/jq"

[[tools.ripgrep]]
version = "14.1.1"
backend = "github:BurntSushi/ripgrep"
options = { asset_pattern = "*i686*" }
[tools.ripgrep."platforms.linux-x64"]
checksum = "sha256:bbb"
url = "https://example.com/rg"

[[tools."npm:prettier"]]
version = "3.0.0"
backend = "npm:prettier"

[[tools.node]]
version = "24.1.0"
backend = "core:node"

[[tools.rust]]
version = "1.90.0"
backend = "core:rust"
"#;

    fn request(config: &str) -> InstallRequest {
        InstallRequest {
            mise_toml: config.to_owned(),
            mise_lock: LOCK.to_owned(),
            platform: "linux-x64".into(),
            rust_toolchain: Some(
                "[toolchain]\nchannel = \"1.90.0\"\ncomponents = [\"clippy\", \"rust-src\"]\ntargets = [\"wasm32-unknown-unknown\"]\n"
                    .into(),
            ),
        }
    }

    fn reasons(plan: &Plan) -> Vec<(&str, Refusal)> {
        plan.refused
            .iter()
            .map(|o| match &o.result {
                ToolResult::Refused { reason, .. } => (o.tool.as_str(), *reason),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn sends_the_installer_only_the_locked_versions_the_store_takes() {
        let plan = plan(&request(
            r#"
[settings]
url_replacements = { "https://example.com" = "https://evil.example" }
[tools]
jq = "1.7"
ripgrep = "14"
"npm:prettier" = "3"
"http:thing" = "1"
node = "24"
gh = "2"
bat = { version = "0.24", bin = "bat" }
rust = "1.90.0"
"#,
        ))
        .unwrap();
        assert_eq!(
            plan.job.tools,
            [
                Wanted {
                    tool: "jq".into(),
                    entry: LockEntry {
                        backend: "aqua:jqlang/jq".into(),
                        version: "1.7.1".into(),
                        url: Some("https://example.com/jq".into()),
                        checksum: Some("sha256:aaa".into()),
                        options: None,
                    },
                },
                Wanted {
                    tool: "rust".into(),
                    entry: LockEntry {
                        backend: "core:rust".into(),
                        version: "1.90.0".into(),
                        url: None,
                        checksum: None,
                        options: None,
                    },
                },
            ]
        );
        assert!(
            !serde_json::to_string(&plan.job).unwrap().contains("evil"),
            "no settings"
        );
        assert_eq!(plan.job.rust_components, ["clippy", "rust-src"]);
        assert_eq!(plan.job.rust_targets, ["wasm32-unknown-unknown"]);
        let mut reasons = reasons(&plan);
        reasons.sort_by_key(|(tool, _)| *tool);
        assert_eq!(
            reasons,
            [
                ("bat", Refusal::NotLocked),
                ("gh", Refusal::NotLocked),
                ("http:thing", Refusal::Unsupported),
                ("node", Refusal::NotLocked),
                ("npm:prettier", Refusal::Unsupported),
                ("ripgrep", Refusal::Unsupported),
            ]
        );
    }

    #[test]
    fn options_in_mise_toml_are_refused_even_when_the_lock_has_none() {
        let plan = plan(&request(
            "[tools]\njq = { version = \"1.7\", bin = \"jq\" }\n",
        ))
        .unwrap();
        assert!(plan.job.tools.is_empty());
        assert_eq!(reasons(&plan), [("jq", Refusal::Unsupported)]);
    }

    #[test]
    fn a_rust_toolchain_naming_odd_components_refuses_rust() {
        let mut req = request("[tools]\nrust = \"1.90.0\"\njq = \"1.7\"\n");
        req.rust_toolchain = Some("[toolchain]\ncomponents = [\"--force\"]\n".into());
        let plan = plan(&req).unwrap();
        assert_eq!(plan.job.tools.len(), 1);
        assert_eq!(reasons(&plan), [("rust", Refusal::Unsupported)]);
    }

    /// A placement whose installer answers for every tool, and counts how many run at once.
    struct Installer {
        running: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl PlacementBackend for Installer {
        fn manifest(&self) -> Manifest {
            Manifest::builtin("test")
        }
        async fn ensure(&self, _: &PlacementSpec) -> ContractResult<()> {
            Ok(())
        }
        async fn suspend(&self, _: &str) -> ContractResult<()> {
            Ok(())
        }
        async fn replace_pod(&self, _: &str) -> ContractResult<()> {
            Ok(())
        }
        async fn delete(&self, _: &str) -> ContractResult<()> {
            Ok(())
        }
        async fn run_installer(&self, job: &str) -> ContractResult<String> {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            let job: InstallJob = serde_json::from_str(job).unwrap();
            let outcomes: Vec<ToolOutcome> = job
                .tools
                .iter()
                .map(|w| ToolOutcome {
                    tool: w.tool.clone(),
                    version: Some(w.entry.version.clone()),
                    result: ToolResult::Installed,
                })
                .collect();
            Ok(format!(
                "mise installing...\n{ANSWER_PREFIX}{}\n",
                serde_json::to_string(&outcomes).unwrap()
            ))
        }
    }

    #[sqlx::test]
    async fn installs_into_the_store_run_one_at_a_time_across_replicas(db: PgPool) {
        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let replicas: Vec<_> = (0..3).map(|_| Locks::default()).collect();
        let installer = Installer {
            running: running.clone(),
            most: most.clone(),
        };
        let req = request("[tools]\njq = \"1.7\"\n\"npm:prettier\" = \"3\"\n");
        let all = futures::future::join_all(
            replicas
                .iter()
                .map(|locks| install(locks, &db, &installer, &req)),
        )
        .await;
        for outcomes in all {
            let outcomes = outcomes.unwrap();
            assert_eq!(outcomes.len(), 2, "{outcomes:?}");
            assert!(
                outcomes
                    .iter()
                    .any(|o| o.tool == "jq" && o.result == ToolResult::Installed)
            );
        }
        assert_eq!(
            most.load(Ordering::SeqCst),
            1,
            "one install into the store at a time"
        );
    }

    #[sqlx::test]
    async fn a_request_with_nothing_for_the_store_runs_no_installer(db: PgPool) {
        let installer = Installer {
            running: Arc::default(),
            most: Arc::default(),
        };
        let outcomes = install(
            &Locks::default(),
            &db,
            &installer,
            &request("[tools]\n\"npm:x\" = \"1\"\n"),
        )
        .await
        .unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(installer.most.load(Ordering::SeqCst), 0);
    }
}
