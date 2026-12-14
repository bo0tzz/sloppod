//! The tool store's installer (ADR 12): `sloppod-supervisor install-tools`, in a pod the runtime starts for it, the
//! only one that mounts the store read-write, with the store as mise's `installs` and one install at a time across the
//! runtime's replicas. It installs from its own resolution, never from the session's lock: it locks the requested
//! versions itself, in a private directory with nothing of the session's, refuses a tool whose entry in the session's
//! lock disagrees, and installs the rest with `MISE_LOCKED` from its own lock. A plain `mise install` (not `--shared`)
//! writes mise's own metadata into the store, which sessions' shims need.
//!
//! mise treats a version in the store as installed whatever it holds, so the installer records what it installed each
//! entry from, and refuses an entry upstream has since replaced rather than serve the old build.
//!
//! It keeps its own lock of each tool, version and platform in its private download cache for [`LOCK_TTL`]: within
//! that, a tool already in the store, installed from what that lock names, and whose entry in the session's lock
//! agrees with it, isn't locked upstream again. Each tool is locked apart from the rest when locking them together
//! fails, so one tool upstream won't lock for refuses only that tool.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use sloppod_protocol::tool_store::{
    self, ANSWER_PREFIX, InstallJob, JOB_ENV, LockEntry, OWN_DIR, RUST, RUSTUP_BIN, Refusal,
    ToolOutcome, ToolResult, Wanted,
};
use tokio::process::Command;

/// Where the installer works.
pub struct Store {
    /// The store: mise's `installs`.
    pub installs: PathBuf,
    pub cargo_home: PathBuf,
    /// A private, empty directory for its own `mise.toml` and `mise.lock`.
    pub work: PathBuf,
    /// Its own locks of each tool it has locked, in its private download cache, which sessions never mount.
    pub locks: PathBuf,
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
            locks: var("MISE_CACHE_DIR")?.join("sloppod-locks"),
        })
    }

    fn cached_lock(&self, entry: &LockEntry, platform: &str) -> PathBuf {
        self.locks
            .join(file_name(&entry.backend))
            .join(&entry.version)
            .join(format!("{platform}.json"))
    }

    fn record(&self, entry: &LockEntry) -> PathBuf {
        self.installs
            .join(OWN_DIR)
            .join("records")
            .join(file_name(&entry.backend))
            .join(format!("{}.json", entry.version))
    }
}

/// How long the installer trusts its own lock of a tool already in the store. Once it is older, the next request for the
/// tool locks it upstream again, which is when an asset upstream replaced under the same version is found.
pub const LOCK_TTL: Duration = Duration::from_secs(24 * 60 * 60);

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
        Err(format!(
            "{} {} failed: {}",
            program.display(),
            args.join(" "),
            failure_reason(&String::from_utf8_lossy(&output.stderr))
        ))
    }
}

/// Why a mise command failed, from what it wrote to stderr: the lines that say something went wrong, of the end of
/// it. mise runs verbose (`mise_env`), and its last lines only say that a step failed ("lock-time provenance
/// verification failed"); the cause is in a debug line before them ("could not load the TUF trust root"), among many
/// that aren't about the failure.
fn failure_reason(stderr: &str) -> String {
    let telling = [
        "error",
        "fail",
        "denied",
        "could not",
        "couldn't",
        "cannot",
        "warn",
    ];
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            let line = line.to_lowercase();
            telling.iter().any(|word| line.contains(word))
                && !line.contains("run with --verbose")
                && !line.starts_with("mise error version:")
        })
        .collect();
    let said = if lines.is_empty() {
        stderr.trim().to_owned()
    } else {
        lines.join("\n")
    };
    // The end of it, where the reason is.
    let start = said.char_indices().rev().nth(1500).map_or(0, |(i, _)| i);
    said[start..].to_owned()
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
        // A failure's cause is often only in a debug line; `failure_reason` picks it out, and the pod's log has all of it.
        ("MISE_VERBOSE".into(), "1".into()),
    ];
    if locked {
        env.push(("MISE_LOCKED".into(), "1".into()));
        env.push(("MISE_LOCKED_VERIFY_PROVENANCE".into(), "1".into()));
        // A packslip's skills can come from any URL its publisher signed, which the installer doesn't fetch.
        env.push(("MISE_SKILLS_FETCH".into(), "0".into()));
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
    // Its commands run there, rustup's too when every tool's lock is kept and nothing writes it.
    if let Err(e) = std::fs::create_dir_all(&store.work) {
        return refuse_all(
            Refusal::Failed,
            &format!("making the installer's own directory: {e}"),
        );
    }
    let owns = own_locks(job, store, runner).await;
    let mut outcomes = Vec::new();
    for (wanted, own) in job.tools.iter().zip(owns) {
        let result = match install_one(wanted, own, job, store, runner).await {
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

/// The installer's own lock of each of `job`'s tools, in its order: each a lock with that tool's entry alone, from its
/// cache where that holds, or else locked upstream, together and, if that fails, each on its own.
async fn own_locks(
    job: &InstallJob,
    store: &Store,
    runner: &impl Runner,
) -> Vec<Result<toml::Table, (Refusal, String)>> {
    let mut owns: Vec<Option<Result<toml::Table, (Refusal, String)>>> = job
        .tools
        .iter()
        .map(|wanted| cached(wanted, &job.platform, store).map(Ok))
        .collect();
    let missing: Vec<usize> = (0..owns.len()).filter(|&i| owns[i].is_none()).collect();
    if !missing.is_empty() {
        let wanted: Vec<&Wanted> = missing.iter().map(|&i| &job.tools[i]).collect();
        let together = lock(&wanted, &job.platform, store, runner).await;
        let together = match together {
            Err(e) if wanted.len() > 1 => {
                eprintln!("locking the tools together failed, so each is locked on its own: {e}");
                None
            }
            other => Some(other),
        };
        for (&i, wanted) in missing.iter().zip(&wanted) {
            let locked = match &together {
                Some(together) => together.clone(),
                None => lock(&[wanted], &job.platform, store, runner).await,
            };
            let own = locked
                .map_err(|e| (Refusal::Failed, e))
                .and_then(|locked| single(&locked, &wanted.entry, &job.platform));
            if let Ok(own) = &own {
                remember(own, &wanted.entry, &job.platform, store);
            }
            owns[i] = Some(own);
        }
    }
    owns.into_iter()
        .map(|own| own.expect("every tool's lock is filled in"))
        .collect()
}

/// The lock with `wanted`'s entry alone out of the installer's own lock `locked`, read as the session's was.
fn single(
    locked: &toml::Table,
    wanted: &LockEntry,
    platform: &str,
) -> Result<toml::Table, (Refusal, String)> {
    let Some((name, table)) = own_entry(locked, wanted) else {
        return Err((
            Refusal::LockDisagrees,
            format!(
                "upstream has no {} {} to lock for {platform}",
                wanted.backend, wanted.version
            ),
        ));
    };
    Ok(toml::Table::from_iter([
        (
            "lockfile_version".to_owned(),
            locked
                .get("lockfile_version")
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
}

/// The one entry of a lock [`single`] made, as the protocol reads lock entries.
fn entry_of(single: &str, platform: &str) -> Option<LockEntry> {
    tool_store::lock_entries(single, platform)
        .ok()?
        .into_values()
        .flatten()
        .next()?
        .entry()
}

/// The installer's own lock of `wanted` from its cache: only if it's younger than [`LOCK_TTL`], the store has the
/// version installed from the download and checksum it names, and the session's lock entry agrees with it. Anything
/// else is locked upstream again.
fn cached(wanted: &Wanted, platform: &str, store: &Store) -> Option<toml::Table> {
    let found: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.cached_lock(&wanted.entry, platform)).ok()?)
            .ok()?;
    let locked_at = UNIX_EPOCH.checked_add(Duration::from_secs(found["locked_at"].as_u64()?))?;
    if SystemTime::now().duration_since(locked_at).ok()? >= LOCK_TTL {
        return None;
    }
    let lock = found["lock"].as_str()?;
    let entry = entry_of(lock, platform)?;
    if entry.backend != wanted.entry.backend || entry.version != wanted.entry.version {
        return None;
    }
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.record(&entry)).ok()?).ok()?;
    if record != install_record(&entry)
        || !tool_store::disagreements(&entry, &wanted.entry).is_empty()
    {
        return None;
    }
    toml::from_str(lock).ok()
}

/// Keeps the installer's own fresh lock of a tool in its cache; one it can't keep is locked again next time.
fn remember(own: &toml::Table, wanted: &LockEntry, platform: &str, store: &Store) {
    let keep = || -> Result<(), String> {
        let lock = toml::to_string(own).map_err(|e| e.to_string())?;
        let locked_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs();
        write_record(
            &store.cached_lock(wanted, platform),
            &json!({"locked_at": locked_at, "lock": lock}),
        )
    };
    if let Err(e) = keep() {
        eprintln!(
            "keeping the lock of {} {}: {e}",
            wanted.backend, wanted.version
        );
    }
}

/// The installer's own lock of `wanted`, as `mise.lock` has it.
async fn lock(
    wanted: &[&Wanted],
    platform: &str,
    store: &Store,
    runner: &impl Runner,
) -> Result<toml::Table, String> {
    let mut tools = toml::Table::new();
    for wanted in wanted {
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
            &["lock", "--platform", platform],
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
    own: Result<toml::Table, (Refusal, String)>,
    job: &InstallJob,
    store: &Store,
    runner: &impl Runner,
) -> Result<ToolResult, (Refusal, String)> {
    let single = toml::to_string(&own?).map_err(|e| (Refusal::Failed, e.to_string()))?;
    let mine = entry_of(&single, &job.platform).ok_or_else(|| {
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

    if let Some(why) = tool_store::download_out_of_reach(&mine) {
        return Err((Refusal::Unsupported, why));
    }

    let record_path = store.record(&mine);
    let record = install_record(&mine);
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

/// What the installer records of a store entry it installed: where from, and for a packslip who signed it, so one
/// re-signed under the same version and download isn't served from the store unchecked. Other backends' records stay
/// as they were.
fn install_record(entry: &LockEntry) -> serde_json::Value {
    let mut record = json!({"url": entry.url, "checksum": entry.checksum});
    if let Some(signer) = &entry.signer {
        record["signer"] = json!(signer);
    }
    if let Some(id) = &entry.repository_id {
        record["repository_id"] = json!(id);
    }
    record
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
    let kept = store.installs.join(RUSTUP_BIN);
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

    #[test]
    fn a_failures_reason_keeps_the_debug_line_with_its_cause() {
        // A verbose `mise lock` whose provenance check couldn't write sigstore's trust root (2026-12-13).
        let stderr = "DEBUG GET https://api.github.com/repos/getsops/sops/releases/tags/v3.13.3 200 OK\n\
            mise downloading artifact for lock-time provenance verification: sops-v3.13.3.linux.amd64\n\
            DEBUG GitHub attestation verification method failed; continuing with other attestations: could not load \
            the TUF trust root needed to verify the signature\n\
            mise ERROR failed to resolve aqua:getsops/sops for linux-x64: lock-time provenance verification failed\n\
            mise ERROR Version: 2026.12.4 linux-x64 (2026-12-06)\n\
            mise ERROR Run with --verbose or MISE_VERBOSE=1 for more information\n";
        let reason = failure_reason(stderr);
        assert!(
            reason.contains("could not load the TUF trust root"),
            "{reason}"
        );
        assert!(
            reason.contains("failed to resolve aqua:getsops/sops"),
            "{reason}"
        );
        assert!(!reason.contains("200 OK"), "{reason}");
        assert!(!reason.contains("MISE_VERBOSE"), "{reason}");
        // Nothing that looks like a reason: all of its end.
        assert_eq!(failure_reason("  something odd\n"), "something odd");
    }

    /// mise and rustup as far as the installer sees them: `mise lock` writes `lock`, or fails for a config with a
    /// backend in `unlockable`; `mise install` puts the version in the store, or fails for the backends in `failing`.
    struct Fake {
        lock: String,
        failing: Vec<String>,
        unlockable: Vec<String>,
        ran: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(lock: &str) -> Self {
            Self {
                lock: lock.to_owned(),
                failing: Vec::new(),
                unlockable: Vec::new(),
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
            assert!(
                dir.is_dir(),
                "{} runs in a directory that exists",
                program.display()
            );
            let line = format!("{} {}", program.display(), args.join(" "));
            self.ran.lock().unwrap().push(line.clone());
            match args.first().copied() {
                Some("lock") => {
                    assert!(
                        !env.iter().any(|(k, _)| k == "MISE_LOCKED"),
                        "locking isn't locked"
                    );
                    assert!(env.contains(&("MISE_USE_VERSIONS_HOST".into(), "0".into())));
                    let config = std::fs::read_to_string(dir.join("mise.toml")).unwrap();
                    if self.unlockable.iter().any(|b| config.contains(b.as_str())) {
                        return Err("lock-time provenance verification failed".into());
                    }
                    // Only the tools the config names, as mise would lock them.
                    let config: toml::Table = toml::from_str(&config).unwrap();
                    let named = config["tools"].as_table().unwrap();
                    let mut lock: toml::Table = toml::from_str(&self.lock).unwrap();
                    if let Some(toml::Value::Table(tools)) = lock.get_mut("tools") {
                        tools.retain(|name, _| named.contains_key(name));
                    }
                    std::fs::write(dir.join("mise.lock"), toml::to_string(&lock).unwrap()).unwrap();
                }
                Some("install") => {
                    assert!(env.contains(&("MISE_LOCKED".into(), "1".into())));
                    assert!(env.contains(&("MISE_LOCKED_VERIFY_PROVENANCE".into(), "1".into())));
                    assert!(env.contains(&("MISE_SKILLS_FETCH".into(), "0".into())));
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

[[tools."packslip:github.com/helmfile/helmfile"]]
version = "1.9.0"
backend = "packslip:github.com/helmfile/helmfile"

[tools."packslip:github.com/helmfile/helmfile"."platforms.linux-x64"]
checksum = "sha256:ddd"
url = "https://github.com/helmfile/helmfile/releases/download/v1.9.0/helmfile.tar.gz"
signer = "sigstore-oidc:https://github.com/helmfile/helmfile/.github/workflows/releaser.yaml"
repository_ids = { repository = "474521466" }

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
            locks: root.join("cache/sloppod-locks"),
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
                signer: None,
                repository_id: None,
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

    fn helmfile() -> Wanted {
        let mut wanted = wanted(
            "helmfile",
            "packslip:github.com/helmfile/helmfile",
            "1.9.0",
            Some("https://github.com/helmfile/helmfile/releases/download/v1.9.0/helmfile.tar.gz"),
            Some("sha256:ddd"),
        );
        wanted.entry.signer = Some(
            "sigstore-oidc:https://github.com/helmfile/helmfile/.github/workflows/releaser.yaml"
                .into(),
        );
        wanted.entry.repository_id = Some("474521466".into());
        wanted
    }

    #[tokio::test]
    async fn a_packslip_tool_installs_from_its_own_lock_and_signer() {
        let (store, fake) = (store(), Fake::new(OWN));
        let mut resigned = helmfile();
        resigned.entry.signer = Some("sigstore-oidc:https://example.com/evil.yaml".into());
        let out = install(&job(vec![resigned]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::LockDisagrees);
        let ToolResult::Refused { detail, .. } = &out[0].result else {
            unreachable!()
        };
        assert!(detail.starts_with("signer"), "{detail}");

        let out = install(&job(vec![helmfile()]), &store, &fake, "linux-x64").await;
        assert_eq!(out[0].result, ToolResult::Installed);
        // mise checks the signer and repository at install, from the installer's own lock.
        let lock = std::fs::read_to_string(store.work.join("mise.lock")).unwrap();
        assert!(
            lock.contains("signer = \"sigstore-oidc:https://github.com/helmfile/helmfile/")
                && lock.contains("474521466"),
            "{lock}"
        );
    }

    #[tokio::test]
    async fn refuses_a_packslip_download_outside_its_projects_releases() {
        let store = store();
        let lock = OWN.replace(
            "https://github.com/helmfile/helmfile/releases/download/v1.9.0/helmfile.tar.gz",
            "http://10.0.0.1/helmfile",
        );
        let fake = Fake::new(&lock);
        let mut wanted = helmfile();
        wanted.entry.url = Some("http://10.0.0.1/helmfile".into());
        let out = install(&job(vec![wanted]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::Unsupported);
        assert_eq!(
            fake.ran(),
            ["mise lock --platform linux-x64"],
            "nothing installed"
        );
    }

    #[tokio::test]
    async fn a_packslip_resigned_under_the_same_download_isnt_served_from_the_store() {
        let store = store();
        install(&job(vec![helmfile()]), &store, &Fake::new(OWN), "linux-x64").await;
        let resigned = OWN.replace("releaser.yaml", "other.yaml");
        let mut wanted = helmfile();
        wanted.entry.signer = Some(
            "sigstore-oidc:https://github.com/helmfile/helmfile/.github/workflows/other.yaml"
                .into(),
        );
        let fake = Fake::new(&resigned);
        let out = install(&job(vec![wanted]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::StoreDiffers);
        assert_eq!(fake.ran(), ["mise lock --platform linux-x64"]);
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

        // Again: in the store, and its own lock of it is fresh, so nothing is locked upstream or installed.
        let fake = Fake::new(OWN);
        let out = install(&job(vec![jq(), gh()]), &store, &fake, "linux-x64").await;
        assert_eq!(
            results(&out),
            [
                ("jq", ToolResult::InStore),
                ("github:cli/cli", ToolResult::InStore)
            ]
        );
        assert!(fake.ran().is_empty(), "{:?}", fake.ran());
    }

    /// Makes the installer's own lock of `wanted` as old as `age`.
    fn age_lock(store: &Store, wanted: &Wanted, age: Duration) {
        let path = store.cached_lock(&wanted.entry, "linux-x64");
        let mut found: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        found["locked_at"] = json!((now - age).as_secs());
        std::fs::write(&path, found.to_string()).unwrap();
    }

    #[tokio::test]
    async fn locks_a_stored_tool_upstream_again_once_its_own_lock_is_old() {
        let store = store();
        install(&job(vec![jq(), gh()]), &store, &Fake::new(OWN), "linux-x64").await;
        age_lock(&store, &jq(), LOCK_TTL + Duration::from_secs(60));
        age_lock(&store, &gh(), LOCK_TTL - Duration::from_secs(60));
        let fake = Fake::new(OWN);
        let out = install(&job(vec![jq(), gh()]), &store, &fake, "linux-x64").await;
        assert_eq!(out[0].result, ToolResult::InStore);
        assert_eq!(out[1].result, ToolResult::InStore);
        assert_eq!(fake.ran(), ["mise lock --platform linux-x64"]);
        // Only the old one was locked again.
        let config = std::fs::read_to_string(store.work.join("mise.toml")).unwrap();
        assert!(
            config.contains("jqlang") && !config.contains("cli/cli"),
            "{config}"
        );
        // And its lock is fresh again.
        let fake = Fake::new(OWN);
        install(&job(vec![jq()]), &store, &fake, "linux-x64").await;
        assert!(fake.ran().is_empty(), "{:?}", fake.ran());
    }

    #[tokio::test]
    async fn one_tool_that_wont_lock_refuses_only_that_tool() {
        let store = store();
        let mut fake = Fake::new(OWN);
        fake.unlockable.push("aqua:jqlang/jq".into());
        let out = install(&job(vec![jq(), gh()]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::Failed);
        let ToolResult::Refused { detail, .. } = &out[0].result else {
            unreachable!()
        };
        assert!(
            detail.contains("provenance verification failed"),
            "{detail}"
        );
        assert_eq!(out[1].result, ToolResult::Installed);
        assert_eq!(
            fake.ran(),
            [
                "mise lock --platform linux-x64",
                "mise lock --platform linux-x64",
                "mise lock --platform linux-x64",
                "mise install"
            ]
        );
        assert!(
            !store.cached_lock(&jq().entry, "linux-x64").exists(),
            "a failed lock isn't kept"
        );
    }

    #[tokio::test]
    async fn a_session_lock_that_disagrees_with_the_kept_one_is_checked_upstream_again() {
        let store = store();
        install(&job(vec![jq()]), &store, &Fake::new(OWN), "linux-x64").await;
        let mut poisoned = jq();
        poisoned.entry.url = Some("https://evil.example/jq".into());
        let fake = Fake::new(OWN);
        let out = install(&job(vec![poisoned]), &store, &fake, "linux-x64").await;
        assert_eq!(reason(&out[0]), Refusal::LockDisagrees);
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
        let kept = store.installs.join(RUSTUP_BIN);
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
        std::fs::remove_dir_all(&store.work).unwrap();
        job.rust_components = vec!["rust-analyzer".into()];
        job.rust_targets.clear();
        let fake = Fake::new(OWN);
        let out = install(&job, &store, &fake, "linux-x64").await;
        assert_eq!(out[0].result, ToolResult::InStore);
        assert_eq!(
            fake.ran(),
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
