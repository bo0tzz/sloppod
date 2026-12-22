//! The tool store (ADR 12): answering a session's `InstallTools`. The runtime reads the session's `mise.toml` only for
//! the tools it names and its `mise.lock` only for the versions and downloads it locks, refuses what the store doesn't
//! take, answers for what the store serves as it is under the installer's own kept lock, and has the installer lock the
//! rest itself and install what the session's lock agrees with. Installs into the store run one at a time across the
//! runtime's replicas, under one lock for the whole store: every install rewrites mise's store-wide
//! `.mise-installs.toml`.

use std::path::Path;
use std::time::{Duration, SystemTime};

use sloppod_base::locks::Locks;
use sloppod_contracts::PlacementBackend;
use sloppod_github::GitHubApp;
use sloppod_protocol::tool_store::{
    self, ANSWER_PREFIX, BACKENDS, InstallJob, InstallRequest, LockEntry, RUST, Refusal,
    ToolOutcome, ToolResult, Wanted,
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
    let mut tools = match config.get("tools") {
        Some(toml::Value::Table(tools)) => tools.clone(),
        Some(_) => return Err("mise.toml's `tools` isn't a table".to_owned()),
        None => toml::Table::new(),
    };
    // Rust named by the repository's `rust-toolchain.toml` (mise's `idiomatic_version_file_enable_tools`) rather than
    // in `[tools]`: its lock entry is under `rust` all the same.
    if request.rust_toolchain.is_some()
        && !tools.contains_key("rust")
        && !tools.contains_key(RUST)
        && lock.contains_key("rust")
    {
        tools.insert("rust".to_owned(), toml::Value::String(String::new()));
    }
    // Rust's components and targets, from its lock entries' options and the toolchain file, which go into the store's
    // toolchain rather than making another build of it.
    let (mut components, mut targets) = (Vec::new(), Vec::new());
    let mut plan = Plan {
        job: InstallJob {
            platform: request.platform.clone(),
            tools: Vec::new(),
            rust_components: Vec::new(),
            rust_targets: Vec::new(),
            renew: false,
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
            let mut entry = entry;
            if entry.backend == RUST {
                match rust_options(entry.options.take()) {
                    Ok((c, t)) => {
                        components.extend(c);
                        targets.extend(t);
                    }
                    Err(e) => {
                        plan.refused.push(refuse(version, Refusal::Unsupported, e));
                        continue;
                    }
                }
            }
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
            } else if has_options(value, entry.backend == RUST) || entry.options.is_some() {
                plan.refused.push(refuse(
                    version,
                    Refusal::Unsupported,
                    "it has tool options, which change the build mise installs but not where: the store holds \
                     only each version's build without options, so the session installs it into its own volume"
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
    let rust_versions = plan
        .job
        .tools
        .iter()
        .filter(|w| w.entry.backend == RUST)
        .map(|w| w.entry.version.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    // The components and targets apply to every rust version of the job, so it has one.
    let one_rust = if rust_versions > 1 {
        Err("the tool store takes one rust version per request".to_owned())
    } else {
        Ok(())
    };
    if rust_versions > 0 {
        let extras = one_rust
            .and_then(|()| match &request.rust_toolchain {
                Some(toolchain) => rust_extras(toolchain),
                None => Ok((Vec::new(), Vec::new())),
            })
            .and_then(|(c, t)| {
                components.extend(c);
                targets.extend(t);
                for name in components.iter().chain(&targets) {
                    if !rust_name(name) {
                        return Err(format!(
                            "rust's components and targets name {name:?}, which isn't a name"
                        ));
                    }
                }
                Ok(())
            });
        match extras {
            Ok(()) => {
                for list in [&mut components, &mut targets] {
                    list.sort();
                    list.dedup();
                }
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
    if kind == "packslip" {
        return "only packslip tools from GitHub (`packslip:github.com/...`) are in the tool store, so the \
                session installs it into its own volume"
            .to_owned();
    }
    format!(
        "{kind} tools aren't in the tool store yet, so the session installs it into its own volume"
    )
}

/// Whether a `mise.toml` tool asks for options (`{ version = "1", bin = "x" }`), which the store doesn't take; rust's
/// components and targets it does.
fn has_options(value: &toml::Value, rust: bool) -> bool {
    match value {
        toml::Value::Table(t) => t
            .keys()
            .any(|k| k != "version" && !(rust && (k == "components" || k == "targets"))),
        toml::Value::Array(a) => a.iter().any(|v| has_options(v, rust)),
        _ => false,
    }
}

/// The components and targets a rust lock entry's options list (`components = "clippy,rustfmt"`); any other option is
/// refused.
fn rust_options(options: Option<serde_json::Value>) -> Result<(Vec<String>, Vec<String>), String> {
    let Some(options) = options else {
        return Ok((Vec::new(), Vec::new()));
    };
    let options = options
        .as_object()
        .ok_or("its lock entry's options aren't a table")?;
    let (mut components, mut targets) = (Vec::new(), Vec::new());
    for (key, value) in options {
        let list = match key.as_str() {
            "components" => &mut components,
            "targets" => &mut targets,
            _ => {
                return Err(format!(
                    "its lock entry has the option {key}, which the store's toolchains don't take"
                ));
            }
        };
        match value {
            serde_json::Value::String(names) => list.extend(
                names
                    .split(',')
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned),
            ),
            serde_json::Value::Array(names) => {
                for name in names {
                    list.push(
                        name.as_str()
                            .ok_or_else(|| format!("its lock entry's {key} aren't names"))?
                            .to_owned(),
                    );
                }
            }
            _ => return Err(format!("its lock entry's {key} aren't names")),
        }
    }
    Ok((components, targets))
}

/// Whether a component or target is a name the installer passes to rustup as it is.
fn rust_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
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
                    .map(str::to_owned)
                    .ok_or_else(|| format!("rust-toolchain.toml's {key} aren't names"))
            })
            .collect()
    };
    Ok((list("components")?, list("targets")?))
}

/// How long minting the installer's GitHub token may take before it runs without one.
const TOKEN_BUDGET: Duration = Duration::from_secs(10);
/// How long the installer's token must last: as long as its Job may run, with time for its pod to start.
const TOKEN_LASTS: Duration =
    Duration::from_secs(sloppod_base::tool_store::DEADLINE.as_secs() + 5 * 60);

/// A public-read token from `app` for the installer's GitHub calls, which are otherwise on the unauthenticated rate
/// limit shared by the cluster's egress; `None` without an App or when it can't mint one in time.
async fn installer_token(app: Option<&GitHubApp>) -> Option<String> {
    let app = app?;
    match tokio::time::timeout(TOKEN_BUDGET, app.public_read_token_lasting(TOKEN_LASTS)).await {
        Ok(Ok(token)) => Some(token),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "minting the tool installer's GitHub token; running it without one");
            None
        }
        Err(_) => {
            tracing::warn!(
                "minting the tool installer's GitHub token took too long; running it without one"
            );
            None
        }
    }
}

/// How long reading the store for what it serves may take before the installer gets every tool.
const STORE_BUDGET: Duration = Duration::from_secs(5);
/// Reads of the store at once: a stalled volume holds no more of the blocking pool than this.
static STORE_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// `read` of the store, off the async workers, since the store is a network volume that can stall; nothing when it
/// takes longer than [`STORE_BUDGET`] or can't be read.
async fn read_store<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let read = async {
        // The permit goes with the read, so one still stalled after the budget keeps holding it.
        let permit = STORE_READS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read()
        })
        .await
        .ok()
    };
    match tokio::time::timeout(STORE_BUDGET, read).await {
        Ok(read) => read,
        Err(_) => {
            tracing::warn!("reading the tool store took too long");
            None
        }
    }
}

/// [`tool_store::served_from_store`], or nothing where the store can't be read in time: the installer gets every tool.
async fn served(store: &Path, job: &InstallJob) -> Vec<usize> {
    let (store, job) = (store.to_owned(), job.clone());
    read_store(move || tool_store::served_from_store(&store, &job, SystemTime::now()))
        .await
        .unwrap_or_default()
}

/// Answers a session's request: what came of each tool it names. A tool the store at `store` (the runtime's read-only
/// mount of it, where it has one) serves as it is, from the installer's own kept lock, is answered without the
/// installer; the installer runs only for the rest. `github` is the session owner's GitHub App, if they have one, whose
/// public-read token the installer's GitHub calls carry. The tools the store takes are recorded as asked for by
/// `owner`, so their kept locks are renewed before they age ([`renew`]).
pub async fn install(
    locks: &Locks,
    db: &PgPool,
    placement: &dyn PlacementBackend,
    github: Option<&GitHubApp>,
    store: Option<&Path>,
    owner: &str,
    request: &InstallRequest,
) -> Result<Vec<ToolOutcome>, String> {
    let Plan {
        mut job,
        refused: mut outcomes,
    } = plan(request)?;
    if store.is_some()
        && let Err(e) = record_requests(db, owner, &job).await
    {
        tracing::warn!(error = %e, "recording the tools asked of the store; their kept locks aren't renewed");
    }
    if let Some(store) = store {
        let served = served(store, &job).await;
        let (in_store, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut job.tools)
            .into_iter()
            .enumerate()
            .partition(|(i, _)| served.contains(i));
        outcomes.extend(in_store.into_iter().map(|(_, w)| ToolOutcome {
            tool: w.tool,
            version: Some(w.entry.version),
            result: ToolResult::InStore,
        }));
        job.tools = rest.into_iter().map(|(_, w)| w).collect();
        if !job.tools.iter().any(|w| w.entry.backend == RUST) {
            job.rust_components.clear();
            job.rust_targets.clear();
        }
        tracing::debug!(
            served = served.len(),
            installer = job.tools.len(),
            "tools the store serves as they are"
        );
    }
    if job.tools.is_empty() {
        return Ok(outcomes);
    }
    outcomes.extend(run_installer(locks, db, placement, github, &job).await?);
    Ok(outcomes)
}

/// Runs the installer on `job`, once every install before it is done, across the replicas, and gives its answer.
async fn run_installer(
    locks: &Locks,
    db: &PgPool,
    placement: &dyn PlacementBackend,
    github: Option<&GitHubApp>,
    job: &InstallJob,
) -> Result<Vec<ToolOutcome>, String> {
    let job = serde_json::to_string(job).map_err(|e| e.to_string())?;
    let log = {
        let _store = locks
            .lock(db, LOCK_KEY)
            .await
            .map_err(|e| format!("waiting for the tool store: {e}"))?;
        // The placement mints it once earlier installers are out of the way, so its lifetime goes to this one.
        placement
            .run_installer(&job, Box::pin(installer_token(github)))
            .await
            .map_err(|e| e.to_string())?
    };
    let answer = log
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(ANSWER_PREFIX))
        .ok_or("the tool installer gave no answer")?;
    serde_json::from_str(answer)
        .map_err(|e| format!("the tool installer's answer doesn't read: {e}"))
}

/// How long after a tool was last asked for its kept lock is still renewed.
pub const RENEW_WHILE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How often one replica looks for kept locks to renew.
pub const RENEW_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long before a kept lock ages ([`tool_store::LOCK_TTL`]) it's renewed: more than [`RENEW_EVERY`], so a look
/// finds it before it ages.
pub const RENEW_AHEAD: Duration = Duration::from_secs(3 * 60 * 60);

/// Records the tools of `job` as asked for by `owner` now.
async fn record_requests(db: &PgPool, owner: &str, job: &InstallJob) -> sqlx::Result<()> {
    for wanted in &job.tools {
        sqlx::query(
            "insert into tool_store_requests (backend, version, platform, tool, owner, requested_at)
             values ($1, $2, $3, $4, $5, now())
             on conflict (backend, version, platform)
             do update set tool = excluded.tool, owner = excluded.owner, requested_at = now()",
        )
        .bind(&wanted.entry.backend)
        .bind(&wanted.entry.version)
        .bind(&job.platform)
        .bind(&wanted.tool)
        .bind(owner)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// A tool asked of the store lately: its name, backend and version (the entry has nothing else; a renewal goes by the
/// kept lock's own entry), and who asked last.
#[derive(Debug, Clone)]
pub struct Request {
    pub platform: String,
    pub wanted: Wanted,
    pub owner: String,
}

/// An installer run that renews kept locks, and whose GitHub App's token its calls carry.
#[derive(Debug, PartialEq, Eq)]
pub struct Renewal {
    pub owner: String,
    pub job: InstallJob,
}

/// The tools asked of the store in the last [`RENEW_WHILE`], the latest first; older ones are forgotten.
pub async fn recent_requests(db: &PgPool) -> sqlx::Result<Vec<Request>> {
    sqlx::query(
        "delete from tool_store_requests where requested_at < now() - make_interval(secs => $1)",
    )
    .bind(RENEW_WHILE.as_secs_f64())
    .execute(db)
    .await?;
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "select platform, tool, backend, version, owner from tool_store_requests order by requested_at desc",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(platform, tool, backend, version, owner)| Request {
            platform,
            wanted: Wanted {
                tool,
                entry: LockEntry {
                    backend,
                    version,
                    url: None,
                    checksum: None,
                    signer: None,
                    repository_id: None,
                    options: None,
                },
            },
            owner,
        })
        .collect())
}

/// The most tools one renewal run takes: its job goes to the installer's pod in an environment variable, which has a
/// size limit, and a session that needs the installer meanwhile waits for the run.
const RENEW_AT_ONCE: usize = 20;

/// The installer runs that renew the kept locks of `requests` (the latest first) due at `now`: those the store would
/// serve as they are but for their age, within [`RENEW_AHEAD`] of aging or past it. Each tool is renewed from the
/// kept lock's own entry, not the one the session asked with, so a session whose lock disagrees doesn't keep it from
/// the others. Runs are per platform, of at most [`RENEW_AT_ONCE`] tools and one rust version, since a run takes one;
/// each with the owner who asked for its tools last.
pub fn due_renewals(store: &Path, requests: &[Request], now: SystemTime) -> Vec<Renewal> {
    let mut renewals: Vec<Renewal> = Vec::new();
    for request in requests {
        let platform = &request.platform;
        let Some(kept) = tool_store::kept_entry(store, &request.wanted.entry, platform) else {
            continue;
        };
        let Some((locked_at, _)) = tool_store::kept_lock_of_any_age(store, &kept, platform) else {
            continue;
        };
        let rust = kept.backend == RUST;
        // A toolchain without its record isn't served whatever its lock, so renewing it would spare nobody a wait.
        if rust && tool_store::rust_extras(store, &kept.version).is_none() {
            continue;
        }
        if locked_at + tool_store::LOCK_TTL > now + RENEW_AHEAD {
            continue;
        }
        let fits = |r: &Renewal| {
            &r.job.platform == platform
                && r.job.tools.len() < RENEW_AT_ONCE
                && !(rust && r.job.tools.iter().any(|w| w.entry.backend == RUST))
        };
        let wanted = Wanted {
            tool: request.wanted.tool.clone(),
            entry: kept,
        };
        match renewals.iter_mut().find(|r| fits(r)) {
            Some(renewal) => renewal.job.tools.push(wanted),
            None => renewals.push(Renewal {
                owner: request.owner.clone(),
                job: InstallJob {
                    platform: platform.clone(),
                    tools: vec![wanted],
                    rust_components: Vec::new(),
                    rust_targets: Vec::new(),
                    renew: true,
                },
            }),
        }
    }
    renewals
}

/// Renews the kept locks of the tools asked of the store lately before they age (ADR 12), so the first session to ask
/// for one after a day doesn't wait on the installer to lock it upstream again: one installer run at a time, on the
/// replica holding the job's lease, while it still holds it. Says whether it got through; a renewal the installer
/// refuses is logged, and its lock, still old, is tried again at the next look.
pub async fn renew(state: &crate::AppState, lease: &sloppod_db::jobs::Lease) -> bool {
    let Some(store) = state.config.tool_store_dir.clone() else {
        return true;
    };
    let requests = match recent_requests(&state.db).await {
        Ok(requests) => requests,
        Err(e) => {
            tracing::warn!(error = %e, "reading the tools asked of the store");
            return false;
        }
    };
    let Some(renewals) =
        read_store(move || due_renewals(&store, &requests, SystemTime::now())).await
    else {
        return false;
    };
    for renewal in renewals {
        if !lease.current().await {
            return true;
        }
        let github = state.credentials.github(&renewal.owner).await.ok();
        let tools = renewal.job.tools.len();
        match run_installer(
            &sloppod_base::locks::LOCKS,
            &state.db,
            state.placement.as_ref(),
            github.as_deref(),
            &renewal.job,
        )
        .await
        {
            Ok(outcomes) => {
                let refused: Vec<_> = outcomes
                    .iter()
                    .filter_map(|o| match &o.result {
                        ToolResult::Refused { detail, .. } => Some(format!("{}: {detail}", o.tool)),
                        _ => None,
                    })
                    .collect();
                if refused.is_empty() {
                    tracing::info!(tools, "renewed the tool store's kept locks");
                } else {
                    tracing::warn!(tools, refused = ?refused, "renewing the tool store's kept locks refused some");
                }
            }
            Err(e) => tracing::warn!(tools, error = %e, "renewing the tool store's kept locks"),
        }
    }
    true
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
            rust_toolchain: None,
        }
    }

    fn with_toolchain(mut request: InstallRequest) -> InstallRequest {
        request.rust_toolchain = Some(
            "[toolchain]\nchannel = \"1.90.0\"\ncomponents = [\"clippy\", \"rust-src\"]\ntargets = [\"wasm32-unknown-unknown\"]\n"
                .into(),
        );
        request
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
    fn sends_packslip_tools_from_github_and_gitlab_and_forgejo_tools_with_what_their_locks_pin() {
        let mut request = request(
            "[tools]\nhelmfile = \"1.9.0\"\nglab = \"1.138.0\"\n\"forgejo:forgejo/forgejo\" = \"17.0.3\"\n\
             elsewhere = \"1.0.0\"\n",
        );
        request.mise_lock = r#"
[[tools.helmfile]]
version = "1.9.0"
backend = "packslip:github.com/helmfile/helmfile"
[tools.helmfile."platforms.linux-x64"]
checksum = "sha256:ccc"
url = "https://github.com/helmfile/helmfile/releases/download/v1.9.0/helmfile.tar.gz"
signer = "sigstore-oidc:https://github.com/helmfile/helmfile/.github/workflows/releaser.yaml"
repository_ids = { repository = "474521466" }

[[tools.glab]]
version = "1.138.0"
backend = "gitlab:gitlab-org/cli"
[tools.glab."platforms.linux-x64"]
checksum = "sha256:ddd"
url = "https://gitlab.com/gitlab-org/cli/-/releases/v1.138.0/downloads/glab"
url_api = "https://gitlab.com/api/v4/projects/34675721/releases/v1.138.0/assets/links/1"

[[tools."forgejo:forgejo/forgejo"]]
version = "17.0.3"
backend = "forgejo:forgejo/forgejo"
[tools."forgejo:forgejo/forgejo"."platforms.linux-x64"]
checksum = "sha256:fff"
url = "https://codeberg.org/forgejo/forgejo/releases/download/v17.0.3/forgejo-17.0.3-linux-amd64"

[[tools.elsewhere]]
version = "1.0.0"
backend = "packslip:example.com/elsewhere"
[tools.elsewhere."platforms.linux-x64"]
checksum = "sha256:eee"
url = "https://example.com/elsewhere"
"#
        .into();
        let plan = plan(&request).unwrap();
        let mut sent: Vec<_> = plan
            .job
            .tools
            .iter()
            .map(|w| (w.tool.as_str(), w.entry.backend.as_str()))
            .collect();
        sent.sort();
        assert_eq!(
            sent,
            [
                ("forgejo:forgejo/forgejo", "forgejo:forgejo/forgejo"),
                ("glab", "gitlab:gitlab-org/cli"),
                ("helmfile", "packslip:github.com/helmfile/helmfile"),
            ]
        );
        let helmfile = plan
            .job
            .tools
            .iter()
            .find(|w| w.tool == "helmfile")
            .unwrap();
        assert!(helmfile.entry.signer.is_some() && helmfile.entry.repository_id.is_some());
        let glab = plan.job.tools.iter().find(|w| w.tool == "glab").unwrap();
        assert_eq!(glab.entry.checksum.as_deref(), Some("sha256:ddd"));
        assert_eq!(reasons(&plan), [("elsewhere", Refusal::Unsupported)]);
        let ToolResult::Refused { detail, .. } = &plan.refused[0].result else {
            panic!("{:?}", plan.refused)
        };
        assert!(detail.contains("only packslip tools from GitHub"));
    }

    #[test]
    fn sends_the_installer_only_the_locked_versions_the_store_takes() {
        let plan = plan(&with_toolchain(request(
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
        )))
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
                        signer: None,
                        repository_id: None,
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
                        signer: None,
                        repository_id: None,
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

    /// sloppod's own files: rust comes from `rust-toolchain.toml`, and its lock entry has the components as options.
    #[test]
    fn plans_rust_from_the_repositorys_own_toolchain_file_and_lock() {
        let toolchain = include_str!("../../../rust-toolchain.toml");
        let plan = plan(&InstallRequest {
            mise_toml: include_str!("../../../mise.toml").to_owned(),
            mise_lock: include_str!("../../../mise.lock").to_owned(),
            platform: "linux-x64".into(),
            rust_toolchain: Some(toolchain.to_owned()),
        })
        .unwrap();
        let rust = plan
            .job
            .tools
            .iter()
            .find(|w| w.entry.backend == RUST)
            .expect("rust is planned");
        assert!(
            toolchain.contains(&format!("\"{}\"", rust.entry.version)),
            "{rust:?}"
        );
        assert_eq!(
            rust.entry.options, None,
            "its components go into the toolchain"
        );
        assert_eq!(plan.job.rust_components, ["clippy", "rustfmt"]);
        assert!(
            plan.job
                .tools
                .iter()
                .any(|w| w.entry.backend == "core:node"),
            "{:?}",
            plan.job.tools
        );
    }

    /// dev/e2e-repo, the repository dev/e2e.sh starts a session on: the run's whole point is that the installer is
    /// asked for both of its tools, so a fixture it won't plan is a fixture the e2e fails on.
    #[test]
    fn plans_the_fake_repositorys_locked_tools() {
        let config: toml::Table = include_str!("../../../dev/e2e-repo/mise.toml")
            .parse()
            .unwrap();
        let plan = plan(&InstallRequest {
            mise_toml: toml::to_string(&config).unwrap(),
            mise_lock: include_str!("../../../dev/e2e-repo/mise.lock").to_owned(),
            platform: "linux-x64".into(),
            rust_toolchain: None,
        })
        .unwrap();
        assert!(plan.refused.is_empty(), "{:?}", plan.refused);
        for (tool, backend) in [
            ("sops", "aqua:getsops/sops"),
            ("age", "aqua:FiloSottile/age"),
        ] {
            let planned = plan
                .job
                .tools
                .iter()
                .find(|w| w.tool == tool)
                .unwrap_or_else(|| panic!("{tool} is planned: {:?}", plan.job.tools));
            let version = config["tools"][tool].as_str().expect("a version");
            assert_eq!(
                (
                    planned.entry.backend.as_str(),
                    planned.entry.version.as_str(),
                    planned.entry.url.is_some() && planned.entry.checksum.is_some()
                ),
                (backend, version, true),
                "{planned:?}"
            );
        }
    }

    #[test]
    fn two_rust_versions_in_one_request_are_refused() {
        let lock =
            format!("{LOCK}\n[[tools.rust]]\nversion = \"1.89.0\"\nbackend = \"core:rust\"\n");
        let mut req = with_toolchain(request(
            "[tools]\nrust = [\"1.90.0\", \"1.89.0\"]\njq = \"1.7\"\n",
        ));
        req.mise_lock = lock;
        let plan = plan(&req).unwrap();
        assert_eq!(plan.job.tools.len(), 1, "jq");
        assert_eq!(
            reasons(&plan),
            [
                ("rust", Refusal::Unsupported),
                ("rust", Refusal::Unsupported)
            ]
        );
    }

    #[test]
    fn a_rust_lock_option_other_than_components_and_targets_is_refused() {
        let lock = format!("{LOCK}\n[tools.rust.options]\nprofile = \"minimal\"\n");
        let mut req = request("[tools]\nrust = \"1.90.0\"\n");
        req.mise_lock = lock;
        let plan = plan(&req).unwrap();
        assert!(plan.job.tools.is_empty());
        assert_eq!(reasons(&plan), [("rust", Refusal::Unsupported)]);
    }

    /// A placement whose installer answers for every tool, and counts how many run at once.
    struct Installer {
        running: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
        tokens: Arc<std::sync::Mutex<Vec<Option<String>>>>,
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
        async fn run_installer(
            &self,
            job: &str,
            github_token: sloppod_contracts::InstallerToken<'_>,
        ) -> ContractResult<String> {
            let token = github_token.await;
            self.tokens.lock().unwrap().push(token);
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
            tokens: Arc::default(),
        };
        let req = request("[tools]\njq = \"1.7\"\n\"npm:prettier\" = \"3\"\n");
        let all = futures::future::join_all(
            replicas
                .iter()
                .map(|locks| install(locks, &db, &installer, None, None, "dev", &req)),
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
            tokens: Arc::default(),
            most: Arc::default(),
        };
        let outcomes = install(
            &Locks::default(),
            &db,
            &installer,
            None,
            None,
            "dev",
            &request("[tools]\n\"npm:x\" = \"1\"\n"),
        )
        .await
        .unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(installer.most.load(Ordering::SeqCst), 0);
    }

    #[sqlx::test]
    async fn the_installer_carries_a_public_read_token_from_the_owners_app(db: PgPool) {
        let installer = Installer {
            running: Arc::default(),
            tokens: Arc::default(),
            most: Arc::default(),
        };
        let (fake, app) = sloppod_github::tests::fake_github().await;
        let req = request("[tools]\njq = \"1.7\"\n");
        install(
            &Locks::default(),
            &db,
            &installer,
            Some(&app),
            None,
            "dev",
            &req,
        )
        .await
        .unwrap();
        install(&Locks::default(), &db, &installer, None, None, "dev", &req)
            .await
            .unwrap();
        let user =
            GitHubApp::for_user_with_api("http://127.0.0.1:1", "t".into(), "octo".into()).unwrap();
        install(
            &Locks::default(),
            &db,
            &installer,
            Some(&user),
            None,
            "dev",
            &req,
        )
        .await
        .unwrap();
        assert_eq!(
            *installer.tokens.lock().unwrap(),
            [Some("token-1".to_owned()), None, None],
            "the App's token; none without an App, or when it can't mint one"
        );
        let minted = fake.minted.lock().unwrap().clone();
        assert_eq!(
            minted.last().unwrap().1,
            serde_json::json!({"repositories": ["site"], "permissions": {"metadata": "read"}})
        );
    }

    /// A store as the installer leaves it with `entry` in it: installed from what its kept lock, `age` old, names.
    fn keep(store: &Path, tool: &str, entry: &LockEntry, age: Duration) {
        let platform = format!(
            "[tools.\"{tool}\".\"platforms.linux-x64\"]\n{}{}",
            entry
                .url
                .as_ref()
                .map(|u| format!("url = \"{u}\"\n"))
                .unwrap_or_default(),
            entry
                .checksum
                .as_ref()
                .map(|c| format!("checksum = \"{c}\"\n"))
                .unwrap_or_default(),
        );
        let lock = format!(
            "lockfile_version = 4\n\n[[tools.\"{tool}\"]]\nversion = \"{}\"\nbackend = \"{}\"\n\n{platform}",
            entry.version, entry.backend
        );
        let locked_at = (std::time::SystemTime::now() - age)
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for (path, value) in [
            (
                tool_store::kept_lock_path(store, entry, "linux-x64"),
                serde_json::json!({"locked_at": locked_at, "lock": lock}),
            ),
            (
                tool_store::record_path(store, entry),
                tool_store::install_record(entry),
            ),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, value.to_string()).unwrap();
        }
    }

    fn jq_entry() -> LockEntry {
        LockEntry {
            backend: "aqua:jqlang/jq".into(),
            version: "1.7.1".into(),
            url: Some("https://example.com/jq".into()),
            checksum: Some("sha256:aaa".into()),
            signer: None,
            repository_id: None,
            options: None,
        }
    }

    fn rust_entry() -> LockEntry {
        LockEntry {
            backend: RUST.into(),
            version: "1.90.0".into(),
            url: None,
            checksum: None,
            signer: None,
            repository_id: None,
            options: None,
        }
    }

    fn temp_store() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sloppod-store-{}", uuid::Uuid::new_v4()))
    }

    fn installer() -> Installer {
        Installer {
            running: Arc::default(),
            tokens: Arc::default(),
            most: Arc::default(),
        }
    }

    fn results(outcomes: &[ToolOutcome]) -> Vec<(&str, ToolResult)> {
        let mut out: Vec<_> = outcomes
            .iter()
            .map(|o| (o.tool.as_str(), o.result.clone()))
            .collect();
        out.sort_by_key(|(tool, _)| *tool);
        out
    }

    #[sqlx::test]
    async fn tools_the_store_serves_under_a_kept_lock_need_no_installer(db: PgPool) {
        let (store, installer) = (temp_store(), installer());
        keep(
            &store,
            "aqua:jqlang/jq",
            &jq_entry(),
            Duration::from_secs(60),
        );
        let req = request("[tools]\njq = \"1.7\"\n\"npm:prettier\" = \"3\"\n");
        let outcomes = install(
            &Locks::default(),
            &db,
            &installer,
            None,
            Some(&store),
            "dev",
            &req,
        )
        .await
        .unwrap();
        assert_eq!(results(&outcomes)[0], ("jq", ToolResult::InStore));
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert!(installer.tokens.lock().unwrap().is_empty(), "no installer");

        // Without the store mounted, the installer runs as before.
        install(&Locks::default(), &db, &installer, None, None, "dev", &req)
            .await
            .unwrap();
        assert_eq!(installer.tokens.lock().unwrap().len(), 1);
    }

    #[sqlx::test]
    async fn the_installer_runs_for_what_the_store_cant_serve_as_it_is(db: PgPool) {
        let installer = installer();
        let req = with_toolchain(request("[tools]\njq = \"1.7\"\nrust = \"1.90.0\"\n"));
        let run = |store: &std::path::PathBuf| {
            let store = store.clone();
            let (installer, db, req) = (&installer, &db, &req);
            async move {
                install(
                    &Locks::default(),
                    db,
                    installer,
                    None,
                    Some(&store),
                    "dev",
                    req,
                )
                .await
                .unwrap()
            }
        };

        // A kept lock a day old: jq is locked again, by the installer.
        let store = temp_store();
        keep(&store, "aqua:jqlang/jq", &jq_entry(), tool_store::LOCK_TTL);
        assert_eq!(
            results(&run(&store).await),
            [
                ("jq", ToolResult::Installed),
                ("rust", ToolResult::Installed)
            ]
        );

        // A session lock that disagrees with the kept one goes to the installer, which checks it upstream.
        let store = temp_store();
        let mut other = jq_entry();
        other.checksum = Some("sha256:other".into());
        keep(&store, "aqua:jqlang/jq", &other, Duration::from_secs(60));
        assert_eq!(
            results(&run(&store).await)[0],
            ("jq", ToolResult::Installed)
        );

        // Kept, but recorded in the store as installed from something else: the installer says how it differs.
        let store = temp_store();
        keep(
            &store,
            "aqua:jqlang/jq",
            &jq_entry(),
            Duration::from_secs(60),
        );
        std::fs::write(
            tool_store::record_path(&store, &jq_entry()),
            tool_store::install_record(&other).to_string(),
        )
        .unwrap();
        assert_eq!(
            results(&run(&store).await)[0],
            ("jq", ToolResult::Installed)
        );

        // Rust in the store without every component and target the toolchain file asks for: the installer adds them.
        let store = temp_store();
        keep(
            &store,
            "aqua:jqlang/jq",
            &jq_entry(),
            Duration::from_secs(60),
        );
        keep(&store, "rust", &rust_entry(), Duration::from_secs(60));
        let extras = tool_store::rust_extras_path(&store, "1.90.0");
        std::fs::create_dir_all(extras.parent().unwrap()).unwrap();
        std::fs::write(
            &extras,
            serde_json::json!({"components": ["clippy"], "targets": []}).to_string(),
        )
        .unwrap();
        let before = installer.tokens.lock().unwrap().len();
        assert_eq!(
            results(&run(&store).await),
            [("jq", ToolResult::InStore), ("rust", ToolResult::Installed)]
        );
        assert_eq!(installer.tokens.lock().unwrap().len(), before + 1);

        // With them all recorded, nothing runs.
        std::fs::write(
            &extras,
            serde_json::json!({
                "components": ["clippy", "rust-src", "rustfmt"],
                "targets": ["wasm32-unknown-unknown"],
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            results(&run(&store).await),
            [("jq", ToolResult::InStore), ("rust", ToolResult::InStore)]
        );
        assert_eq!(installer.tokens.lock().unwrap().len(), before + 1);
    }

    #[sqlx::test]
    async fn rust_is_served_as_it_is_only_with_its_toolchain_recorded(db: PgPool) {
        let (store, installer) = (temp_store(), installer());
        keep(&store, "rust", &rust_entry(), Duration::from_secs(60));
        let req = request("[tools]\nrust = \"1.90.0\"\n");
        // No components or targets asked for, but nothing recorded of the toolchain: the installer runs.
        let outcomes = install(
            &Locks::default(),
            &db,
            &installer,
            None,
            Some(&store),
            "dev",
            &req,
        )
        .await
        .unwrap();
        assert_eq!(results(&outcomes), [("rust", ToolResult::Installed)]);
        assert_eq!(installer.tokens.lock().unwrap().len(), 1);

        let extras = tool_store::rust_extras_path(&store, "1.90.0");
        std::fs::create_dir_all(extras.parent().unwrap()).unwrap();
        std::fs::write(
            &extras,
            serde_json::json!({"components": [], "targets": []}).to_string(),
        )
        .unwrap();
        let outcomes = install(
            &Locks::default(),
            &db,
            &installer,
            None,
            Some(&store),
            "dev",
            &req,
        )
        .await
        .unwrap();
        assert_eq!(results(&outcomes), [("rust", ToolResult::InStore)]);
        assert_eq!(installer.tokens.lock().unwrap().len(), 1);
    }

    fn rust_recorded(store: &std::path::Path, version: &str) {
        let extras = tool_store::rust_extras_path(store, version);
        std::fs::create_dir_all(extras.parent().unwrap()).unwrap();
        std::fs::write(
            &extras,
            serde_json::json!({"components": [], "targets": []}).to_string(),
        )
        .unwrap();
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn tools_asked_of_the_store_are_renewed_before_their_kept_locks_age(db: PgPool) {
        let (store, installer) = (temp_store(), installer());
        keep(
            &store,
            "aqua:jqlang/jq",
            &jq_entry(),
            Duration::from_secs(60),
        );
        keep(&store, "rust", &rust_entry(), Duration::from_secs(60));
        rust_recorded(&store, "1.90.0");
        let req = request("[tools]\njq = \"1.7\"\nrust = \"1.90.0\"\n\"npm:prettier\" = \"3\"\n");
        install(
            &Locks::default(),
            &db,
            &installer,
            None,
            Some(&store),
            "octo",
            &req,
        )
        .await
        .unwrap();
        assert!(installer.tokens.lock().unwrap().is_empty(), "served as is");

        let requests = recent_requests(&db).await.unwrap();
        let mut asked: Vec<_> = requests
            .iter()
            .map(|r| (r.wanted.tool.as_str(), r.owner.as_str()))
            .collect();
        asked.sort();
        assert_eq!(
            asked,
            [("jq", "octo"), ("rust", "octo")],
            "only what the store takes"
        );

        let now = SystemTime::now();
        assert_eq!(
            due_renewals(&store, &requests, now),
            [],
            "the locks are fresh"
        );
        let soon = now + tool_store::LOCK_TTL - RENEW_AHEAD + Duration::from_secs(120);
        let due = due_renewals(&store, &requests, soon);
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(due[0].owner, "octo");
        assert!(due[0].job.renew);
        let mut tools: Vec<_> = due[0].job.tools.iter().map(|w| w.tool.as_str()).collect();
        tools.sort();
        assert_eq!(tools, ["jq", "rust"]);
        // Past its age too: the next look renews what an earlier one missed.
        let later = now + tool_store::LOCK_TTL * 2;
        assert_eq!(due_renewals(&store, &requests, later).len(), 1);

        // The renewal is an installer run like a session's, one at a time across replicas.
        let outcomes = run_installer(&Locks::default(), &db, &installer, None, &due[0].job)
            .await
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(installer.tokens.lock().unwrap().len(), 1);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn tools_not_asked_for_lately_are_forgotten_and_not_renewed(db: PgPool) {
        let (store, installer) = (temp_store(), installer());
        keep(
            &store,
            "aqua:jqlang/jq",
            &jq_entry(),
            Duration::from_secs(60),
        );
        let req = request("[tools]\njq = \"1.7\"\n");
        // Without the store mounted, nothing is kept to renew, so nothing is recorded.
        install(&Locks::default(), &db, &installer, None, None, "dev", &req)
            .await
            .unwrap();
        assert!(recent_requests(&db).await.unwrap().is_empty());

        install(
            &Locks::default(),
            &db,
            &installer,
            None,
            Some(&store),
            "dev",
            &req,
        )
        .await
        .unwrap();
        assert_eq!(recent_requests(&db).await.unwrap().len(), 1);
        sqlx::query("update tool_store_requests set requested_at = now() - interval '8 days'")
            .execute(&db)
            .await
            .unwrap();
        assert!(recent_requests(&db).await.unwrap().is_empty());
        let left: i64 = sqlx::query_scalar("select count(*) from tool_store_requests")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 0, "forgotten");
    }

    fn asked(tool: &str, entry: LockEntry) -> Request {
        Request {
            platform: "linux-x64".into(),
            wanted: Wanted {
                tool: tool.into(),
                entry,
            },
            owner: "dev".into(),
        }
    }

    #[test]
    fn kept_locks_the_store_would_serve_are_renewed_from_their_own_entries() {
        let store = temp_store();
        let old = tool_store::LOCK_TTL - Duration::from_secs(60);
        keep(&store, "aqua:jqlang/jq", &jq_entry(), old);
        let mut other_rust = rust_entry();
        other_rust.version = "1.89.0".into();
        for rust in [rust_entry(), other_rust.clone()] {
            keep(&store, "rust", &rust, old);
            rust_recorded(&store, &rust.version);
        }
        let mut unrecorded_rust = rust_entry();
        unrecorded_rust.version = "1.88.0".into();
        keep(&store, "rust", &unrecorded_rust, old);
        // A session asked with a lock that disagrees with the kept one: the kept one is renewed all the same, for the
        // sessions whose lock agrees.
        let mut kept = jq_entry();
        kept.version = "1.8.0".into();
        keep(&store, "aqua:jqlang/jq", &kept, old);
        let mut asked_otherwise = kept.clone();
        asked_otherwise.checksum = Some("sha256:other".into());
        // Upstream replaced it under the same version: the store doesn't serve it, so it isn't renewed.
        let mut replaced = jq_entry();
        replaced.version = "1.5.0".into();
        keep(&store, "aqua:jqlang/jq", &replaced, old);
        let mut newer = replaced.clone();
        newer.checksum = Some("sha256:newer".into());
        std::fs::write(
            tool_store::record_path(&store, &replaced),
            tool_store::install_record(&newer).to_string(),
        )
        .unwrap();
        let mut never_kept = jq_entry();
        never_kept.version = "1.6.0".into();

        let due = due_renewals(
            &store,
            &[
                asked("jq", jq_entry()),
                asked("rust", rust_entry()),
                asked("rust", other_rust),
                asked("rust", unrecorded_rust),
                asked("jq", asked_otherwise),
                asked("jq", replaced),
                asked("jq", never_kept),
            ],
            SystemTime::now(),
        );
        let runs: Vec<Vec<String>> = due
            .iter()
            .map(|r| {
                r.job
                    .tools
                    .iter()
                    .map(|w| format!("{}@{}", w.tool, w.entry.version))
                    .collect()
            })
            .collect();
        assert_eq!(
            runs,
            [
                vec![
                    "jq@1.7.1".to_owned(),
                    "rust@1.90.0".to_owned(),
                    "jq@1.8.0".to_owned()
                ],
                vec!["rust@1.89.0".to_owned()],
            ]
        );
        let renewed = due[0].job.tools.iter().find(|w| w.entry.version == "1.8.0");
        assert_eq!(
            renewed.unwrap().entry,
            kept,
            "from the kept lock's own entry"
        );
    }

    #[test]
    fn a_renewal_run_takes_a_bounded_number_of_tools() {
        let store = temp_store();
        let old = tool_store::LOCK_TTL - Duration::from_secs(60);
        let requests: Vec<_> = (0..RENEW_AT_ONCE + 5)
            .map(|i| {
                let mut entry = jq_entry();
                entry.version = format!("1.{i}.0");
                keep(&store, "aqua:jqlang/jq", &entry, old);
                asked("jq", entry)
            })
            .collect();
        let due = due_renewals(&store, &requests, SystemTime::now());
        let sizes: Vec<_> = due.iter().map(|r| r.job.tools.len()).collect();
        assert_eq!(sizes, [RENEW_AT_ONCE, 5]);
    }
}
