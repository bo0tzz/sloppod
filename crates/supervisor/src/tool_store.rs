//! The tool store's installer (ADR 12): `sloppod-supervisor install-tools`, in a pod the runtime starts for it, the
//! only one that mounts the store read-write, with the store as mise's `installs` and one install at a time across the
//! runtime's replicas. It installs from its own resolution, never from the session's lock: it locks the requested
//! versions itself, in a private directory with nothing of the session's, refuses a tool whose entry in the session's
//! lock disagrees, and installs the rest with `MISE_LOCKED` from its own lock. A plain `mise install` (not `--shared`)
//! writes mise's own metadata into the store, which sessions' shims need.
//!
//! mise treats a version in the store as installed whatever it holds, so the installer records what it installed each
//! entry from, and refuses an entry upstream has since replaced rather than serve the old build.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::json;
use sloppod_protocol::tool_store::{
    self, ANSWER_PREFIX, InstallJob, JOB_ENV, LockEntry, OWN_DIR, RUST, Refusal, ToolOutcome,
    ToolResult, Wanted,
};
use tokio::process::Command;

/// Where the installer works.
pub struct Store {
    /// The store: mise's `installs`.
    pub installs: PathBuf,
    pub cargo_home: PathBuf,
    /// A private, empty directory for its own `mise.toml` and `mise.lock`.
    pub work: PathBuf,
}

impl Store {
    /// From the environment the runtime gives the installer's pod.
    fn from_env() -> anyhow::Result<Self> {
        let var = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("{name} isn't set"))
        };
        Ok(Self {
            installs: var("MISE_DATA_DIR")?.join("installs"),
            cargo_home: var("CARGO_HOME")?,
            work: std::env::temp_dir().join("sloppod-installer"),
        })
    }

    fn record(&self, entry: &LockEntry) -> PathBuf {
        self.installs
            .join(OWN_DIR)
            .join("records")
            .join(file_name(&entry.backend))
            .join(format!("{}.json", entry.version))
    }
}

/// A backend as a file name, e.g. `github_3acli_2fcli`: anything but letters, digits, `.` and `-` as `_` and its
/// code, so two backends never share one.
fn file_name(backend: &str) -> String {
    backend
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c.to_string()
            } else {
                format!("_{:02x}", c as u32)
            }
        })
        .collect()
}

/// mise's name for the platform the installer runs on, e.g. `linux-x64`.
pub fn platform() -> String {
    let os = std::env::consts::OS;
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    format!("{os}-{arch}")
}

/// Runs the installer's commands; tests fake them.
pub trait Runner {
    /// Runs `program` in `dir` with `env` added, and gives why it failed.
    fn run(
        &self,
        dir: &Path,
        program: &Path,
        args: &[&str],
        env: &[(String, String)],
    ) -> impl Future<Output = Result<(), String>>;
}

pub struct Commands;

impl Runner for Commands {
    async fn run(
        &self,
        dir: &Path,
        program: &Path,
        args: &[&str],
        env: &[(String, String)],
    ) -> Result<(), String> {
        let output = Command::new(program)
            .args(args)
            .envs(env.iter().cloned())
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| format!("running {}: {e}", program.display()))?;
        // Its output goes to the pod's log, for whoever looks into a failure, and not to the answer's line.
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        // The end of what it said, where the reason is.
        let start = stderr.char_indices().rev().nth(1500).map_or(0, |(i, _)| i);
        Err(format!(
            "{} {} failed: {}",
            program.display(),
            args.join(" "),
            &stderr[start..]
        ))
    }
}

/// The installer's entry point: reads its job, installs, and prints its answer.
pub async fn main() -> anyhow::Result<()> {
    let job: InstallJob = serde_json::from_str(
        &std::env::var(JOB_ENV).map_err(|_| anyhow::anyhow!("{JOB_ENV} isn't set"))?,
    )?;
    let store = Store::from_env()?;
    let outcomes = install(&job, &store, &Commands, &platform()).await;
    println!("{ANSWER_PREFIX}{}", serde_json::to_string(&outcomes)?);
    Ok(())
}

/// mise's settings for the installer's own commands: nothing of a session's or the image's configuration, its own
/// directory trusted, and its own download hashed where a release publishes no checksum.
fn mise_env(work: &Path, locked: bool) -> Vec<(String, String)> {
    let parent = work.parent().unwrap_or(work);
    let mut env = vec![
        ("MISE_YES".into(), "1".into()),
        ("MISE_USE_VERSIONS_HOST".into(), "0".into()),
        (
            "MISE_TRUSTED_CONFIG_PATHS".into(),
            work.display().to_string(),
        ),
        (
            "MISE_GLOBAL_CONFIG_FILE".into(),
            work.join("no-global-config.toml").display().to_string(),
        ),
        ("MISE_CEILING_PATHS".into(), parent.display().to_string()),
    ];
    if locked {
        env.push(("MISE_LOCKED".into(), "1".into()));
        env.push(("MISE_LOCKED_VERIFY_PROVENANCE".into(), "1".into()));
    }
    env
}

/// Installs `job`'s tools into the store, on `platform`, and says what came of each.
pub async fn install(
    job: &InstallJob,
    store: &Store,
    runner: &impl Runner,
    platform: &str,
) -> Vec<ToolOutcome> {
    let refuse_all = |reason, detail: &str| {
        job.tools
            .iter()
            .map(|w| refused(w, reason, detail))
            .collect::<Vec<_>>()
    };
    if job.platform != platform {
        return refuse_all(
            Refusal::Unsupported,
            &format!(
                "the tool store holds {platform} tools, not {}",
                job.platform
            ),
        );
    }
    let own = match lock(job, store, runner).await {
        Ok(own) => own,
        Err(e) => return refuse_all(Refusal::Failed, &e),
    };
    let mut outcomes = Vec::new();
    for wanted in &job.tools {
        let result = match install_one(wanted, &own, job, store, runner).await {
            Ok(result) => result,
            Err((reason, detail)) => ToolResult::Refused { reason, detail },
        };
        outcomes.push(ToolOutcome {
            tool: wanted.tool.clone(),
            version: Some(wanted.entry.version.clone()),
            result,
        });
    }
    outcomes
}

fn refused(wanted: &Wanted, reason: Refusal, detail: &str) -> ToolOutcome {
    ToolOutcome::refused(&wanted.tool, Some(&wanted.entry.version), reason, detail)
}

/// The installer's own lock of the requested versions, as `mise.lock` has it.
async fn lock(
    job: &InstallJob,
    store: &Store,
    runner: &impl Runner,
) -> Result<toml::Table, String> {
    let mut tools = toml::Table::new();
    for wanted in &job.tools {
        let versions = tools
            .entry(wanted.entry.backend.clone())
            .or_insert_with(|| toml::Value::Array(Vec::new()));
        if let toml::Value::Array(versions) = versions {
            versions.push(wanted.entry.version.clone().into());
        }
    }
    let config = toml::to_string(&toml::Table::from_iter([(
        "tools".to_owned(),
        toml::Value::Table(tools),
    )]))
    .map_err(|e| e.to_string())?;
    write_work(store, &config, None)?;
    runner
        .run(
            &store.work,
            Path::new("mise"),
            &["lock", "--platform", &job.platform],
            &mise_env(&store.work, false),
        )
        .await?;
    let lock = std::fs::read_to_string(store.work.join("mise.lock"))
        .map_err(|e| format!("reading the installer's own mise.lock: {e}"))?;
    toml::from_str(&lock).map_err(|e| format!("the installer's own mise.lock doesn't parse: {e}"))
}

/// Replaces the private directory's `mise.toml`, and its `mise.lock` with `lock` or none.
fn write_work(store: &Store, config: &str, lock: Option<&str>) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&store.work)?;
        std::fs::write(store.work.join("mise.toml"), config)?;
        match lock {
            Some(lock) => std::fs::write(store.work.join("mise.lock"), lock),
            None => match std::fs::remove_file(store.work.join("mise.lock")) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    };
    write().map_err(|e| format!("writing the installer's own mise.toml: {e}"))
}

/// The entry of the installer's own lock for `wanted`'s backend and version: its name in the lock and its table.
fn own_entry<'a>(own: &'a toml::Table, wanted: &LockEntry) -> Option<(&'a str, &'a toml::Value)> {
    own.get("tools")?
        .as_table()?
        .iter()
        .find_map(|(name, entries)| {
            let entries = match entries {
                toml::Value::Array(entries) => entries.iter().collect::<Vec<_>>(),
                one => vec![one],
            };
            entries
                .into_iter()
                .find(|e| {
                    e.get("backend").and_then(|b| b.as_str()) == Some(&wanted.backend)
                        && e.get("version").and_then(|v| v.as_str()) == Some(&wanted.version)
                })
                .map(|e| (name.as_str(), e))
        })
}

async fn install_one(
    wanted: &Wanted,
    own: &toml::Table,
    job: &InstallJob,
    store: &Store,
    runner: &impl Runner,
) -> Result<ToolResult, (Refusal, String)> {
    let Some((name, table)) = own_entry(own, &wanted.entry) else {
        return Err((
            Refusal::LockDisagrees,
            format!(
                "upstream has no {} {} to lock for {}",
                wanted.entry.backend, wanted.entry.version, job.platform
            ),
        ));
    };
    // Its entry alone, in a lock of its own, read as the session's was.
    let single = toml::to_string(&toml::Table::from_iter([
        (
            "lockfile_version".to_owned(),
            own.get("lockfile_version")
                .cloned()
                .unwrap_or(toml::Value::Integer(4)),
        ),
        (
            "tools".to_owned(),
            toml::Value::Table(toml::Table::from_iter([(
                name.to_owned(),
                toml::Value::Array(vec![table.clone()]),
            )])),
        ),
    ]))
    .map_err(|e| (Refusal::Failed, e.to_string()))?;
    let mine = tool_store::lock_entries(&single, &job.platform)
        .ok()
        .and_then(|entries| entries.into_values().flatten().next())
        .and_then(|e| e.entry())
        .ok_or_else(|| {
            (
                Refusal::Failed,
                "the installer's own lock entry doesn't read".to_owned(),
            )
        })?;
    let differs = tool_store::disagreements(&mine, &wanted.entry);
    if !differs.is_empty() {
        return Err((Refusal::LockDisagrees, differs.join("; ")));
    }

    // The installer's own download is what a tool's checksum comes from where its release publishes none, so one
    // without a checksum wasn't hashed at all; rustup checks rust's against its channel manifest.
    if mine.backend != RUST && (mine.url.is_none() || mine.checksum.is_none()) {
        return Err((
            Refusal::Failed,
            format!(
                "the installer's own lock has no download and checksum for it on {}",
                job.platform
            ),
        ));
    }

    let record_path = store.record(&mine);
    let record = json!({"url": mine.url, "checksum": mine.checksum});
    let result = match std::fs::read(&record_path) {
        Ok(found) => {
            let found: serde_json::Value = serde_json::from_slice(&found).unwrap_or_default();
            if found != record {
                return Err((
                    Refusal::StoreDiffers,
                    format!(
                        "the store's {} {} was installed from {} ({}), and upstream now names {} ({}); it's not served \
                         until the store's entry is replaced",
                        mine.backend,
                        mine.version,
                        found["url"].as_str().unwrap_or("nothing"),
                        found["checksum"].as_str().unwrap_or("no checksum"),
                        mine.url.as_deref().unwrap_or("nothing"),
                        mine.checksum.as_deref().unwrap_or("no checksum"),
                    ),
                ));
            }
            ToolResult::InStore
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // What an install is from is recorded as pending first, and as the entry's record only once mise has
            // finished: a pending one left behind is an install cut short (a deadline, an eviction), whose leftovers
            // go before it's installed again.
            let pending = record_path.with_extension("pending");
            if pending.exists() {
                let spec = format!("{}@{}", mine.backend, mine.version);
                if let Err(e) = runner
                    .run(
                        &store.work,
                        Path::new("mise"),
                        &["uninstall", &spec],
                        &mise_env(&store.work, false),
                    )
                    .await
                {
                    eprintln!("removing what an earlier install of {spec} left: {e}");
                }
            }
            write_record(&pending, &record).map_err(|e| (Refusal::Failed, e))?;
            let config = toml::to_string(&toml::Table::from_iter([(
                "tools".to_owned(),
                toml::Value::Table(toml::Table::from_iter([(
                    mine.backend.clone(),
                    toml::Value::String(mine.version.clone()),
                )])),
            )]))
            .map_err(|e| (Refusal::Failed, e.to_string()))?;
            write_work(store, &config, Some(&single)).map_err(|e| (Refusal::Failed, e))?;
            runner
                .run(
                    &store.work,
                    Path::new("mise"),
                    &["install"],
                    &mise_env(&store.work, true),
                )
                .await
                .map_err(|e| (Refusal::Failed, e))?;
            std::fs::rename(&pending, &record_path)
                .map_err(|e| (Refusal::Failed, format!("recording the store's entry: {e}")))?;
            ToolResult::Installed
        }
        Err(e) => return Err((Refusal::Failed, format!("reading the store's record: {e}"))),
    };
    if mine.backend == RUST {
        rust_extras(&mine.version, job, store, runner)
            .await
            .map_err(|e| (Refusal::Failed, e))?;
    }
    Ok(result)
}

fn write_record(path: &Path, record: &serde_json::Value) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().expect("a record is in a directory"))?;
        let partial = path.with_extension("partial");
        std::fs::write(&partial, record.to_string())?;
        std::fs::rename(partial, path)
    };
    write().map_err(|e| format!("recording what the store's entry is installed from: {e}"))
}

/// Adds the components and targets the session's `rust-toolchain.toml` lists to the store's toolchain, which a
/// session can't do itself with the store read-only, and keeps the rustup binary the sessions' proxies link to.
async fn rust_extras(
    version: &str,
    job: &InstallJob,
    store: &Store,
    runner: &impl Runner,
) -> Result<(), String> {
    // The rustup mise installed in this pod's `CARGO_HOME`; for a toolchain already in the store, which this pod
    // installed nothing for, the one kept there.
    let fresh = store.cargo_home.join("bin").join("rustup");
    let kept = store.installs.join(OWN_DIR).join("bin").join("rustup");
    if fresh.exists() {
        let keep = || -> std::io::Result<()> {
            std::fs::create_dir_all(kept.parent().expect("in a directory"))?;
            let partial = kept.with_extension("partial");
            std::fs::copy(&fresh, &partial)?;
            std::fs::rename(&partial, &kept)
        };
        keep().map_err(|e| format!("keeping rustup in the store: {e}"))?;
    }
    for (what, names) in [
        ("component", &job.rust_components),
        ("target", &job.rust_targets),
    ] {
        if names.is_empty() {
            continue;
        }
        let mut args = vec![what, "add", "--toolchain", version];
        args.extend(names.iter().map(String::as_str));
        runner.run(&store.work, &kept, &args, &[]).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// mise and rustup as far as the installer sees them: `mise lock` writes `lock`, `mise install` puts the version
    /// in the store, or fails for the backends in `failing`.
    struct Fake {
        lock: String,
        failing: Vec<String>,
        ran: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(lock: &str) -> Self {
            Self {
                lock: lock.to_owned(),
                failing: Vec::new(),
                ran: Mutex::default(),
            }
        }

        fn ran(&self) -> Vec<String> {
            self.ran.lock().unwrap().clone()
        }
    }

    impl Runner for Fake {
        async fn run(
            &self,
            dir: &Path,
            program: &Path,
            args: &[&str],
            env: &[(String, String)],
        ) -> Result<(), String> {
            let line = format!("{} {}", program.display(), args.join(" "));
            self.ran.lock().unwrap().push(line.clone());
            match args.first().copied() {
                Some("lock") => {
                    assert!(
                        !env.iter().any(|(k, _)| k == "MISE_LOCKED"),
                        "locking isn't locked"
                    );
                    assert!(env.contains(&("MISE_USE_VERSIONS_HOST".into(), "0".into())));
                    std::fs::write(dir.join("mise.lock"), &self.lock).unwrap();
                }
                Some("install") => {
                    assert!(env.contains(&("MISE_LOCKED".into(), "1".into())));
                    assert!(env.contains(&("MISE_LOCKED_VERIFY_PROVENANCE".into(), "1".into())));
                    let config = std::fs::read_to_string(dir.join("mise.toml")).unwrap();
                    if self.failing.iter().any(|b| config.contains(b.as_str())) {
                        return Err("download failed".into());
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    const OWN: &str = r#"
lockfile_version = 4

[[tools."aqua:jqlang/jq"]]
version = "1.7.1"
backend = "aqua:jqlang/jq"

[tools."aqua:jqlang/jq"."platforms.linux-x64"]
checksum = "sha256:aaa"
url = "https://example.com/jq"
provenance = "github-attestations"

[[tools."github:cli/cli"]]
version = "2.62.0"
backend = "github:cli/cli"

[tools."github:cli/cli"."platforms.linux-x64"]
checksum = "sha256:ccc"
url = "https://example.com/gh"

[[tools."core:rust"]]
version = "1.90.0"
backend = "core:rust"
"#;

    fn store() -> Store {
        let root =
            std::env::temp_dir().join(format!("sloppod-tool-store-{}", uuid::Uuid::new_v4()));
        let store = Store {
            installs: root.join("installs"),
            cargo_home: root.join("cargo"),
            work: root.join("work"),
        };
        std::fs::create_dir_all(store.cargo_home.join("bin")).unwrap();
        std::fs::write(store.cargo_home.join("bin/rustup"), "rustup").unwrap();
        store
    }

    fn wanted(
        tool: &str,
        backend: &str,
        version: &str,
        url: Option<&str>,
        checksum: Option<&str>,
    ) -> Wanted {
        Wanted {
            tool: tool.into(),
            entry: LockEntry {
                backend: backend.into(),
                version: version.into(),
                url: url.map(Into::into),
                checksum: checksum.map(Into::into),
                options: None,
            },
        }
    }

    fn jq() -> Wanted {
        wanted(
            "jq",
            "aqua:jqlang/jq",
            "1.7.1",
            Some("https://example.com/jq"),
            Some("sha256:aaa"),
        )
    }

    fn gh() -> Wanted {
        wanted(
            "github:cli/cli",
            "github:cli/cli",
            "2.62.0",
            Some("https://example.com/gh"),
            Some("sha256:ccc"),
        )
    }

    fn job(tools: Vec<Wanted>) -> InstallJob {
        InstallJob {
            platform: "linux-x64".into(),
            tools,
            rust_components: Vec::new(),
            rust_targets: Vec::new(),
        }
    }

    fn results(outcomes: &[ToolOutcome]) -> Vec<(&str, ToolResult)> {
        outcomes
            .iter()
            .map(|o| (o.tool.as_str(), o.result.clone()))
            .collect()
    }

    fn reason(outcome: &ToolOutcome) -> Refusal {
        match &outcome.result {
            ToolResult::Refused { reason, .. } => *reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn installs_from_its_own_lock_what_the_sessions_agrees_with() {
        let (store, fake) = (store(), Fake::new(OWN));
        let out = install(&job(vec![jq(), gh()]), &store, &fake, "linux-x64").await;
        assert_eq!(
            results(&out),
            [
                ("jq", ToolResult::Installed),
                ("github:cli/cli", ToolResult::Installed)
            ]
        );
        assert_eq!(
            fake.ran(),
            [
                "mise lock --platform linux-x64",
                "mise install",
                "mise install"
            ]
        );
        // The lock it installed the last from is its own, with only that tool in it.
        let lock = std::fs::read_to_string(store.work.join("mise.lock")).unwrap();
        assert!(
            lock.contains("github:cli/cli") && !lock.contains("jqlang"),
            "{lock}"
        );
        let config = std::fs::read_to_string(store.work.join("mise.toml")).unwrap();
        assert_eq!(config.trim(), "[tools]\n\"github:cli/cli\" = \"2.62.0\"");

        // Again: in the store, nothing installed.
        let fake = Fake::new(OWN);
        let out = install(&job(vec![jq()]), &store, &fake, "linux-x64").await;
        assert_eq!(results(&out), [("jq", ToolResult::InStore)]);
        assert_eq!(fake.ran(), ["mise lock --platform linux-x64"]);
    }

    #[tokio::test]
    async fn refuses_a_tool_whose_session_lock_disagrees_with_upstream() {
        let (store, fake) = (store(), Fake::new(OWN));
        let mut poisoned = jq();
        poisoned.entry.url = Some("https://evil.example/jq".into());
        let mut optioned = gh();
        optioned.entry.options = Some(json!({"asset_pattern": "*i686*"}));
        let out = install(&job(vec![poisoned, optioned]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::LockDisagrees);
        assert_eq!(reason(&out[1]), Refusal::LockDisagrees);
        let ToolResult::Refused { detail, .. } = &out[0].result else {
            unreachable!()
        };
        assert!(detail.contains("https://evil.example/jq"), "{detail}");
        let ToolResult::Refused { detail, .. } = &out[1].result else {
            unreachable!()
        };
        assert!(detail.starts_with("options"), "{detail}");
        assert_eq!(
            fake.ran(),
            ["mise lock --platform linux-x64"],
            "nothing installed"
        );
    }

    #[tokio::test]
    async fn refuses_a_store_entry_upstream_has_since_replaced() {
        let store = store();
        install(&job(vec![jq()]), &store, &Fake::new(OWN), "linux-x64").await;
        // Upstream replaced the asset under the same version, and both locks name the new one.
        let replaced = OWN.replace("sha256:aaa", "sha256:new");
        let mut fresh = jq();
        fresh.entry.checksum = Some("sha256:new".into());
        let fake = Fake::new(&replaced);
        let out = install(&job(vec![fresh]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::StoreDiffers);
        let ToolResult::Refused { detail, .. } = &out[0].result else {
            unreachable!()
        };
        assert!(
            detail.contains("sha256:aaa") && detail.contains("sha256:new"),
            "{detail}"
        );
        assert_eq!(
            fake.ran(),
            ["mise lock --platform linux-x64"],
            "nothing installed"
        );
    }

    #[tokio::test]
    async fn an_install_cut_short_is_cleared_and_installed_again_not_served() {
        let store = store();
        let mut fake = Fake::new(OWN);
        fake.failing.push("aqua:jqlang/jq".into());
        let out = install(&job(vec![jq(), gh()]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::Failed);
        assert_eq!(out[1].result, ToolResult::Installed);
        assert!(
            !store.record(&jq().entry).exists(),
            "not recorded as in the store"
        );
        // Tried again, as after a pod killed mid-install: what it left is uninstalled, and it's installed afresh.
        let fake = Fake::new(OWN);
        let out = install(&job(vec![jq()]), &store, &fake, "linux-x64").await;
        assert_eq!(out[0].result, ToolResult::Installed);
        assert_eq!(
            fake.ran(),
            [
                "mise lock --platform linux-x64",
                "mise uninstall aqua:jqlang/jq@1.7.1",
                "mise install"
            ]
        );
        assert!(store.record(&jq().entry).exists());
    }

    #[tokio::test]
    async fn refuses_a_download_its_own_lock_has_no_checksum_for() {
        let store = store();
        let unhashed = OWN.replace("checksum = \"sha256:aaa\"\n", "");
        let fake = Fake::new(&unhashed);
        let mut session = jq();
        session.entry.checksum = None;
        let out = install(&job(vec![session]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::Failed);
        assert_eq!(
            fake.ran(),
            ["mise lock --platform linux-x64"],
            "nothing installed"
        );
    }

    #[tokio::test]
    async fn rust_gets_the_toolchain_files_components_and_targets() {
        let store = store();
        let fake = Fake::new(OWN);
        let mut job = job(vec![wanted("rust", RUST, "1.90.0", None, None)]);
        job.rust_components = vec!["clippy".into(), "rust-src".into()];
        job.rust_targets = vec!["wasm32-unknown-unknown".into()];
        let out = install(&job, &store, &fake, "linux-x64").await;
        assert_eq!(out[0].result, ToolResult::Installed);
        let kept = store.installs.join(OWN_DIR).join("bin/rustup");
        assert!(kept.exists(), "rustup is kept in the store");
        let rustup = kept.display().to_string();
        assert_eq!(
            fake.ran()[2..],
            [
                format!("{rustup} component add --toolchain 1.90.0 clippy rust-src"),
                format!("{rustup} target add --toolchain 1.90.0 wasm32-unknown-unknown"),
            ]
        );

        // A later installer's pod has no rustup of its own for a toolchain already in the store: it uses the kept one.
        std::fs::remove_dir_all(&store.cargo_home).unwrap();
        job.rust_components = vec!["rust-analyzer".into()];
        job.rust_targets.clear();
        let fake = Fake::new(OWN);
        let out = install(&job, &store, &fake, "linux-x64").await;
        assert_eq!(out[0].result, ToolResult::InStore);
        assert_eq!(
            fake.ran()[1..],
            [format!(
                "{rustup} component add --toolchain 1.90.0 rust-analyzer"
            )]
        );
    }

    #[tokio::test]
    async fn refuses_another_platform_without_locking() {
        let (store, fake) = (store(), Fake::new(OWN));
        let mut job = job(vec![jq()]);
        job.platform = "macos-arm64".into();
        let out = install(&job, &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::Unsupported);
        assert!(fake.ran().is_empty());
    }

    #[test]
    fn backends_make_distinct_file_names() {
        assert_eq!(file_name("github:cli/cli"), "github_3acli_2fcli");
        assert_ne!(file_name("github:a-b/c"), file_name("github:a/b-c"));
    }
}
