//! The tool store (ADR 12): what a session asks its installer for over the supervisor link, what the runtime has the
//! installer do, and what comes of each tool. The installer never installs from a session's `mise.lock`: it locks the
//! requested versions itself and refuses a tool whose entry in the session's lock disagrees with its own.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The backends whose tools the store takes: they lock a URL and checksum per platform from a source the session
/// doesn't choose (packslip also the signer the project committed to, and only for projects on GitHub: see
/// [`PACKSLIP`]), or (rust) a version rustup checks against its channel manifest. A `gitlab:` or `forgejo:` release's
/// links can point to any host, which locking fetches, so the chart holds the installer's egress to public addresses.
/// Others keep installing into the session's own volume: `http:` and `s3:` (the session gives the source), `conda:`
/// (its dependencies are locked outside the tool's entry), `vfox:` and asdf plugins (plugin code runs to install), and
/// `npm:`, `pypi:`, `cargo:`, `go:` and the like (they lock only a version or a dependency graph).
pub const BACKENDS: &[&str] = &["aqua", "github", "gitlab", "forgejo", "packslip", "core"];

/// The packslip projects the store takes: a packslip project names the host mise fetches its release list from, and
/// on GitHub everything locking fetches is GitHub's. The installer's egress policy would hold a project elsewhere to
/// public addresses too; this stays as defence in depth, with [`download_out_of_reach`], which needs a forge whose
/// release downloads it knows.
pub const PACKSLIP: &str = "packslip:github.com/";

/// Rust's backend: its lock entry is only a version, and the installer also adds the components and targets the
/// session's `rust-toolchain.toml` lists.
pub const RUST: &str = "core:rust";

/// The supervisor's subcommand that runs the installer, in the pod the runtime starts for it.
pub const INSTALL_COMMAND: &str = "install-tools";
/// The environment variable that carries the installer's [`InstallJob`], as JSON.
pub const JOB_ENV: &str = "SLOPPOD_INSTALL_JOB";
/// What starts the installer's answer on its standard output: a line of this and the outcomes as a JSON list.
pub const ANSWER_PREFIX: &str = "sloppod-tool-store-answer: ";
/// Where in the store the installer keeps what isn't mise's: what each entry was installed from (`records`), its own
/// lock of each tool (`locks`), the components and targets it added to each rust toolchain (`rust`), and the rustup
/// binary rustup's proxies are links to (`bin/rustup`).
pub const OWN_DIR: &str = ".sloppod";
/// Where in the store rust's toolchains are: the installer's `RUSTUP_HOME`.
pub const RUSTUP_DIR: &str = ".rustup";
/// Where in the store the rustup binary is that sessions' proxies (`cargo`, `rustc`, ...) link to.
pub const RUSTUP_BIN: &str = ".sloppod/bin/rustup";
/// Where a session pod mounts the store, read-only.
pub const SESSION_MOUNT: &str = "/opt/sloppod/tool-store";
/// The environment variable that tells a session's supervisor where the store is mounted; unset where the runtime has
/// no store.
pub const SESSION_ENV: &str = "SLOPPOD_TOOL_STORE";

/// A session's request: its files as they are, which the runtime reads only for the tools and locked versions it asks
/// for, never for settings or tool options to install with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRequest {
    pub mise_toml: String,
    pub mise_lock: String,
    /// mise's name for the session's platform, e.g. `linux-x64`.
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_toolchain: Option<String>,
}

/// What came of one tool of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutcome {
    /// The tool as the session's `mise.toml` names it, e.g. `jq` or `github:cli/cli`.
    pub tool: String,
    /// The version its lock asks for, when it asks for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(flatten)]
    pub result: ToolResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ToolResult {
    /// Installed into the store now.
    Installed,
    /// The store had it, installed from what the installer's lock still names.
    InStore,
    Refused {
        reason: Refusal,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The session's lock has no entry (or none for its platform) for it.
    NotLocked,
    /// The session's lock entry differs from the installer's own lock of the same version.
    LockDisagrees,
    /// The store's entry was installed from another URL or checksum than upstream names now.
    StoreDiffers,
    /// A backend, tool options or platform the store doesn't take.
    Unsupported,
    /// Locking, downloading, the provenance check or installing failed.
    Failed,
}

impl ToolOutcome {
    pub fn refused(
        tool: &str,
        version: Option<&str>,
        reason: Refusal,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            tool: tool.to_owned(),
            version: version.map(str::to_owned),
            result: ToolResult::Refused {
                reason,
                detail: detail.into(),
            },
        }
    }
}

/// What the runtime has the installer do: the tools and versions to install, each with the session's lock entry for
/// them to check against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallJob {
    pub platform: String,
    pub tools: Vec<Wanted>,
    /// From the session's `rust-toolchain.toml`, for the rust versions among `tools`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rust_components: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rust_targets: Vec<String>,
    /// Lock every tool upstream again, even one whose kept lock still holds: the runtime renewing kept locks before
    /// they age.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub renew: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wanted {
    pub tool: String,
    /// The session's lock entry for it.
    pub entry: LockEntry,
}

/// What of a lock entry the installer compares, for one platform; `url_api`, `checksum_source` and `provenance` aren't
/// compared, and `provenance` is checked as the installer installs. packslip's `signer` and repository id
/// (`repository_ids.repository`) are compared: mise checks both at install, so a session lock that names others would
/// fail to install it. The `owner` id an older mise recorded there isn't: mise ignores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockEntry {
    pub backend: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// Who signed a packslip release, e.g. `sigstore-oidc:<workflow>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    /// The forge's id of the repository that signed a packslip release, so one re-created under its name doesn't pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Tool options (`asset_pattern`, `bin`, ...), which change what's installed but not where.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
}

/// A lock entry as `mise.lock` has it, before it's known to name a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub backend: Option<String>,
    pub version: String,
    pub url: Option<String>,
    pub checksum: Option<String>,
    pub signer: Option<String>,
    pub repository_id: Option<String>,
    pub options: Option<Value>,
}

impl RawEntry {
    pub fn entry(&self) -> Option<LockEntry> {
        Some(LockEntry {
            backend: self.backend.clone()?,
            version: self.version.clone(),
            url: self.url.clone(),
            checksum: self.checksum.clone(),
            signer: self.signer.clone(),
            repository_id: self.repository_id.clone(),
            options: self.options.clone(),
        })
    }
}

/// A `mise.lock`'s entries for `platform`, by the tool name they're under. An entry's platform part is a table
/// `"platforms.<platform>"` in it, or `<platform>` in a `platforms` table.
pub fn lock_entries(lock: &str, platform: &str) -> Result<BTreeMap<String, Vec<RawEntry>>, String> {
    let lock: toml::Table =
        toml::from_str(lock).map_err(|e| format!("mise.lock doesn't parse: {e}"))?;
    let mut out = BTreeMap::new();
    let Some(tools) = lock.get("tools") else {
        return Ok(out);
    };
    let tools = tools
        .as_table()
        .ok_or("mise.lock's `tools` isn't a table")?;
    for (name, entries) in tools {
        let entries = match entries {
            toml::Value::Array(entries) => entries.iter().collect::<Vec<_>>(),
            one @ toml::Value::Table(_) => vec![one],
            _ => return Err(format!("mise.lock's entry for {name} isn't a table")),
        };
        let mut parsed = Vec::new();
        for entry in entries {
            let entry = entry
                .as_table()
                .ok_or_else(|| format!("mise.lock's entry for {name} isn't a table"))?;
            let Some(version) = entry.get("version").and_then(|v| v.as_str()) else {
                return Err(format!("mise.lock's entry for {name} has no version"));
            };
            let platform_part = entry
                .get(&format!("platforms.{platform}"))
                .or_else(|| entry.get("platforms").and_then(|p| p.get(platform)));
            let field = |key: &str| {
                platform_part
                    .and_then(|p| p.get(key))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            };
            let options = entry
                .get("options")
                .filter(|o| o.as_table().is_none_or(|t| !t.is_empty()))
                .map(|o| serde_json::to_value(o).unwrap_or(Value::Null));
            parsed.push(RawEntry {
                backend: entry
                    .get("backend")
                    .and_then(|b| b.as_str())
                    .map(str::to_owned),
                version: version.to_owned(),
                url: field("url"),
                checksum: field("checksum"),
                signer: field("signer"),
                repository_id: platform_part
                    .and_then(|p| p.get("repository_ids"))
                    .and_then(|ids| ids.get("repository"))
                    .map(|id| match id {
                        toml::Value::String(id) => id.clone(),
                        other => other.to_string(),
                    }),
                options,
            });
        }
        out.insert(name.clone(), parsed);
    }
    Ok(out)
}

/// How the installer's own lock entry and the session's differ, field by field; empty when they agree.
pub fn disagreements(own: &LockEntry, session: &LockEntry) -> Vec<String> {
    let mut out = Vec::new();
    let mut compare = |field: &str, own: Option<String>, session: Option<String>| {
        if own != session {
            let show = |v: Option<String>| v.unwrap_or_else(|| "nothing".to_owned());
            out.push(format!(
                "{field}: the session's lock has {}, upstream {}",
                show(session),
                show(own)
            ));
        }
    };
    compare(
        "backend",
        Some(own.backend.clone()),
        Some(session.backend.clone()),
    );
    compare(
        "version",
        Some(own.version.clone()),
        Some(session.version.clone()),
    );
    compare("url", own.url.clone(), session.url.clone());
    compare("checksum", own.checksum.clone(), session.checksum.clone());
    compare("signer", own.signer.clone(), session.signer.clone());
    compare(
        "repository id",
        own.repository_id.clone(),
        session.repository_id.clone(),
    );
    compare(
        "options",
        own.options.as_ref().map(Value::to_string),
        session.options.as_ref().map(Value::to_string),
    );
    out
}

/// The backend part of a tool or backend name (`github` of `github:cli/cli`), if it names one.
pub fn backend_kind(name: &str) -> Option<&str> {
    name.split_once(':').map(|(kind, _)| kind)
}

/// Whether the store takes tools of this backend, e.g. `aqua:jqlang/jq`. A backend with options in brackets
/// (`github:cli/cli[bin=gh]`) isn't taken: options don't change the store's path.
pub fn supported_backend(backend: &str) -> bool {
    backend_kind(backend).is_some_and(|kind| BACKENDS.contains(&kind))
        && (backend_kind(backend) != Some("packslip") || backend.starts_with(PACKSLIP))
        && backend
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
}

/// Why the installer won't download what its own lock names for `entry`, if it won't: a packslip's artifact URL is
/// the publisher's to choose, so it has to be one of the project's own GitHub release downloads.
pub fn download_out_of_reach(entry: &LockEntry) -> Option<String> {
    let project = entry.backend.strip_prefix(PACKSLIP)?;
    let prefix = format!("https://github.com/{project}/releases/download/");
    let url = entry.url.as_deref().unwrap_or_default();
    let in_reach = url
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(&prefix));
    (!in_reach).then(|| {
        format!("its packslip downloads it from {url}, not from the project's own GitHub releases ({prefix}...)")
    })
}

/// Whether a version is one the installer passes to mise as it is: an exact version, not a prefix, path or reference.
pub fn plain_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
        && !version.contains(':')
}

/// How long the installer's own lock of a tool already in the store is trusted. Once it is older, the next request for
/// the tool locks it upstream again, which is when an asset upstream replaced under the same version is found; the
/// runtime renews the kept locks of tools asked for lately before they get that old, so no session waits on it.
pub const LOCK_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// A backend as a file name, e.g. `github_3acli_2fcli`: anything but letters, digits, `.` and `-` as `_` and its
/// code, so two backends never share one.
pub fn file_name(backend: &str) -> String {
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

/// Where in the store at `store` the installer records what it installed `entry`'s backend and version from.
pub fn record_path(store: &Path, entry: &LockEntry) -> PathBuf {
    store
        .join(OWN_DIR)
        .join("records")
        .join(file_name(&entry.backend))
        .join(format!("{}.json", entry.version))
}

/// Where in the store the installer keeps its own lock of `entry`'s backend and version for `platform`: the lock with
/// that tool's entry alone, and when it locked it (`{"locked_at": <unix seconds>, "lock": "<toml>"}`).
pub fn kept_lock_path(store: &Path, entry: &LockEntry, platform: &str) -> PathBuf {
    store
        .join(OWN_DIR)
        .join("locks")
        .join(file_name(&entry.backend))
        .join(&entry.version)
        .join(format!("{platform}.json"))
}

/// Where in the store the installer records the components and targets it has added to a rust toolchain
/// (`{"components": [...], "targets": [...]}`).
pub fn rust_extras_path(store: &Path, version: &str) -> PathBuf {
    store
        .join(OWN_DIR)
        .join("rust")
        .join(format!("{version}.json"))
}

/// What the installer records of a store entry it installed: where from, and for a packslip who signed it, so one
/// re-signed under the same version and download isn't served from the store unchecked. Other backends' records stay
/// as they were.
pub fn install_record(entry: &LockEntry) -> Value {
    let mut record = serde_json::json!({"url": entry.url, "checksum": entry.checksum});
    if let Some(signer) = &entry.signer {
        record["signer"] = serde_json::json!(signer);
    }
    if let Some(id) = &entry.repository_id {
        record["repository_id"] = serde_json::json!(id);
    }
    record
}

/// The one entry of a lock with a single tool's entry in it, as [`lock_entries`] reads it.
pub fn single_entry(lock: &str, platform: &str) -> Option<LockEntry> {
    lock_entries(lock, platform)
        .ok()?
        .into_values()
        .flatten()
        .next()?
        .entry()
}

/// The installer's own lock of `wanted` kept in the store at `store`, as `mise.lock` text, when the store can serve
/// `wanted` from it as it is: the lock is younger than [`LOCK_TTL`] at `now`, the store has the version recorded as
/// installed from the download (and signer) it names, and the session's lock entry agrees with it. The installer goes
/// by it rather than locking upstream again, and the runtime answers a request without starting the installer when
/// every tool passes (ADR 12): a kept lock is the installer's own resolution, so the session's lock is still checked
/// against the installer's, never trusted.
pub fn kept_lock(
    store: &Path,
    wanted: &LockEntry,
    platform: &str,
    now: SystemTime,
) -> Option<String> {
    let (locked_at, lock) = kept_lock_of_any_age(store, wanted, platform)?;
    if now.duration_since(locked_at).ok()? >= LOCK_TTL {
        return None;
    }
    Some(lock)
}

/// The entry of the installer's own lock of `wanted`'s backend and version kept in the store, whatever it says.
pub fn kept_entry(store: &Path, wanted: &LockEntry, platform: &str) -> Option<LockEntry> {
    let found: Value =
        serde_json::from_slice(&std::fs::read(kept_lock_path(store, wanted, platform)).ok()?)
            .ok()?;
    single_entry(found["lock"].as_str()?, platform)
}

/// The installer's own lock of `wanted` kept in the store, and when it locked it, where [`kept_lock`] would pass it
/// at some age: what the runtime renews before it ages, so no session waits on the installer to lock it again.
pub fn kept_lock_of_any_age(
    store: &Path,
    wanted: &LockEntry,
    platform: &str,
) -> Option<(SystemTime, String)> {
    let found: Value =
        serde_json::from_slice(&std::fs::read(kept_lock_path(store, wanted, platform)).ok()?)
            .ok()?;
    let locked_at = UNIX_EPOCH.checked_add(Duration::from_secs(found["locked_at"].as_u64()?))?;
    let lock = found["lock"].as_str()?;
    let entry = single_entry(lock, platform)?;
    if entry.backend != wanted.backend || entry.version != wanted.version {
        return None;
    }
    if entry.backend != RUST && (entry.url.is_none() || entry.checksum.is_none()) {
        return None;
    }
    if download_out_of_reach(&entry).is_some() {
        return None;
    }
    let record: Value =
        serde_json::from_slice(&std::fs::read(record_path(store, &entry)).ok()?).ok()?;
    if record != install_record(&entry) || !disagreements(&entry, wanted).is_empty() {
        return None;
    }
    Some((locked_at, lock.to_owned()))
}

/// The components and targets the installer has recorded adding to the store's rust `version`; `None` where it has
/// recorded none, as for a toolchain it hasn't finished (it writes the record last) or installed before it kept one.
pub fn rust_extras(store: &Path, version: &str) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    let found: Value =
        serde_json::from_slice(&std::fs::read(rust_extras_path(store, version)).ok()?).ok()?;
    let names = |key: &str| -> Option<BTreeSet<String>> {
        found
            .get(key)?
            .as_array()?
            .iter()
            .map(|n| n.as_str().map(str::to_owned))
            .collect()
    };
    Some((names("components")?, names("targets")?))
}

/// Which of `job`'s tools the store serves as it is, without the installer, by index: those [`kept_lock`] passes and,
/// for rust, whose toolchain is recorded with every component and target the job asks for.
pub fn served_from_store(store: &Path, job: &InstallJob, now: SystemTime) -> Vec<usize> {
    job.tools
        .iter()
        .enumerate()
        .filter(|(_, w)| kept_lock(store, &w.entry, &job.platform, now).is_some())
        .filter(|(_, w)| {
            w.entry.backend != RUST
                || rust_extras(store, &w.entry.version).is_some_and(|(components, targets)| {
                    job.rust_components.iter().all(|c| components.contains(c))
                        && job.rust_targets.iter().all(|t| targets.contains(t))
                })
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"
lockfile_version = 4

[[tools.jq]]
version = "1.7.1"
backend = "aqua:jqlang/jq"

[tools.jq."platforms.linux-x64"]
checksum = "sha256:aaa"
url = "https://example.com/jq-linux-x64"
url_api = "https://api.example.com/1"
checksum_source = "mise-versions"
provenance = "github-attestations"

[[tools.ripgrep]]
version = "14.1.1"
backend = "github:BurntSushi/ripgrep"
options = { asset_pattern = "*i686*" }

[tools.ripgrep.platforms.linux-x64]
checksum = "sha256:bbb"
url = "https://example.com/rg"

[[tools.rust]]
version = "1.90.0"
backend = "core:rust"

[[tools.helmfile]]
version = "1.9.0"
backend = "packslip:github.com/helmfile/helmfile"
specifiers = ["1.9.0"]

[tools.helmfile."platforms.linux-x64"]
checksum = "sha256:ccc"
url = "https://github.com/helmfile/helmfile/releases/download/v1.9.0/helmfile_1.9.0_linux_amd64.tar.gz"
signer = "sigstore-oidc:https://github.com/helmfile/helmfile/.github/workflows/releaser.yaml"
repository_ids = { repository = "474521466" }
"#;

    #[test]
    fn reads_each_entry_for_the_platform() {
        let entries = lock_entries(LOCK, "linux-x64").unwrap();
        let jq = &entries["jq"][0];
        assert_eq!(jq.backend.as_deref(), Some("aqua:jqlang/jq"));
        assert_eq!(jq.url.as_deref(), Some("https://example.com/jq-linux-x64"));
        assert_eq!(jq.checksum.as_deref(), Some("sha256:aaa"));
        assert_eq!(jq.options, None);
        let rg = &entries["ripgrep"][0];
        assert_eq!(
            rg.checksum.as_deref(),
            Some("sha256:bbb"),
            "nested platforms tables"
        );
        assert_eq!(
            rg.options,
            Some(serde_json::json!({"asset_pattern": "*i686*"}))
        );
        let rust = &entries["rust"][0];
        assert_eq!((rust.url.as_ref(), rust.version.as_str()), (None, "1.90.0"));
        let other = lock_entries(LOCK, "macos-arm64").unwrap();
        assert_eq!(
            other["jq"][0].url, None,
            "nothing for a platform it doesn't lock"
        );
    }

    #[test]
    fn entries_that_differ_only_in_what_isnt_compared_agree() {
        let own = lock_entries(LOCK, "linux-x64").unwrap()["jq"][0]
            .entry()
            .unwrap();
        let session = LOCK
            .replace("https://api.example.com/1", "https://elsewhere")
            .replace("mise-versions", "github")
            .replace("github-attestations", "none");
        let session = lock_entries(&session, "linux-x64").unwrap()["jq"][0]
            .entry()
            .unwrap();
        assert!(disagreements(&own, &session).is_empty());
    }

    #[test]
    fn a_changed_url_checksum_or_options_disagrees() {
        let own = lock_entries(LOCK, "linux-x64").unwrap();
        for (from, to, field) in [
            (
                "https://example.com/jq-linux-x64",
                "https://evil.example/jq",
                "url",
            ),
            ("sha256:aaa", "sha256:fff", "checksum"),
        ] {
            let session = lock_entries(&LOCK.replace(from, to), "linux-x64").unwrap();
            let found = disagreements(
                &own["jq"][0].entry().unwrap(),
                &session["jq"][0].entry().unwrap(),
            );
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].starts_with(field), "{found:?}");
        }
        let mut plain = own["ripgrep"][0].entry().unwrap();
        plain.options = None;
        let found = disagreements(&plain, &own["ripgrep"][0].entry().unwrap());
        assert!(found[0].starts_with("options"), "{found:?}");
    }

    #[test]
    fn a_packslip_entry_keeps_its_signer_and_repository() {
        let entries = lock_entries(LOCK, "linux-x64").unwrap();
        let helmfile = entries["helmfile"][0].entry().unwrap();
        assert_eq!(
            helmfile.signer.as_deref(),
            Some(
                "sigstore-oidc:https://github.com/helmfile/helmfile/.github/workflows/releaser.yaml"
            )
        );
        assert_eq!(helmfile.repository_id.as_deref(), Some("474521466"));
        assert!(disagreements(&helmfile, &helmfile).is_empty());
        for (from, to, field) in [
            ("releaser.yaml", "evil.yaml", "signer"),
            ("474521466", "1", "repository id"),
        ] {
            let session = lock_entries(&LOCK.replace(from, to), "linux-x64").unwrap();
            let found = disagreements(&helmfile, &session["helmfile"][0].entry().unwrap());
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].starts_with(field), "{found:?}");
        }
        // An older mise also recorded the owner's id, which mise ignores.
        let older = LOCK.replace(
            "{ repository = \"474521466\" }",
            "{ repository = \"474521466\", owner = \"9\" }",
        );
        let older = lock_entries(&older, "linux-x64").unwrap()["helmfile"][0]
            .entry()
            .unwrap();
        assert!(disagreements(&helmfile, &older).is_empty());
        let mut unsigned = helmfile.clone();
        unsigned.signer = None;
        let found = disagreements(&helmfile, &unsigned);
        assert!(found[0].starts_with("signer"), "{found:?}");
    }

    #[test]
    fn a_packslip_downloads_only_from_its_projects_github_releases() {
        let entries = lock_entries(LOCK, "linux-x64").unwrap();
        let helmfile = entries["helmfile"][0].entry().unwrap();
        assert_eq!(download_out_of_reach(&helmfile), None);
        for url in [
            "https://example.com/helmfile",
            "http://github.com/helmfile/helmfile/releases/download/v1.9.0/x",
            "https://github.com/someone/else/releases/download/v1.9.0/x",
            "https://github.com/helmfile/helmfile.evil.example/x",
            "https://github.com.evil.example/helmfile/helmfile/releases/download/v1/x",
        ] {
            let mut moved = helmfile.clone();
            moved.url = Some(url.into());
            assert!(download_out_of_reach(&moved).is_some(), "{url}");
        }
        let mut cased = helmfile.clone();
        cased.url = Some("https://github.com/Helmfile/Helmfile/releases/download/v1.9.0/x".into());
        assert_eq!(download_out_of_reach(&cased), None);
        let jq = entries["jq"][0].entry().unwrap();
        assert_eq!(download_out_of_reach(&jq), None, "only packslip's");
    }

    #[test]
    fn only_the_stores_backends_and_plain_versions_are_taken() {
        assert!(supported_backend("aqua:jqlang/jq"));
        assert!(supported_backend("github:cli/cli"));
        assert!(supported_backend("core:node"));
        assert!(supported_backend("packslip:github.com/helmfile/helmfile"));
        assert!(supported_backend("gitlab:gitlab-org/cli"));
        assert!(supported_backend("forgejo:forgejo/forgejo"));
        for backend in [
            "npm:prettier",
            "cargo:ripgrep",
            "http:tool",
            "packslip:example.com/tool",
            "packslip:gitlab.com/group/tool",
            "s3:tool",
            "conda:python",
            "vfox:version-fox/vfox-nodejs",
            "asdf:jdx/mise-glab",
            "github:cli/cli[bin=gh]",
            "jq",
        ] {
            assert!(!supported_backend(backend), "{backend}");
        }
        assert!(plain_version("1.7.1"));
        assert!(plain_version("2.0.0-rc.1+build"));
        for version in ["", "latest\"", "ref:main", "path:/x", "../1", "1 2"] {
            assert!(!plain_version(version), "{version}");
        }
    }

    #[test]
    fn outcomes_say_what_came_of_each_tool() {
        let refused = ToolOutcome::refused("jq", Some("1.7.1"), Refusal::LockDisagrees, "url");
        let json = serde_json::to_value(&refused).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"tool": "jq", "version": "1.7.1", "result": "refused", "reason": "lock_disagrees", "detail": "url"})
        );
        assert_eq!(
            serde_json::from_value::<ToolOutcome>(json).unwrap(),
            refused
        );
    }

    #[test]
    fn a_request_and_its_answer_cross_the_link() {
        use crate::link::{FromSupervisor, ToSupervisor};
        let id = uuid::Uuid::nil();
        let ask = FromSupervisor::InstallTools {
            id,
            request: InstallRequest {
                mise_toml: "[tools]\njq = \"1.7\"\n".into(),
                mise_lock: LOCK.into(),
                platform: "linux-x64".into(),
                rust_toolchain: None,
            },
        };
        let wire = serde_json::to_value(&ask).unwrap();
        assert_eq!(wire["type"], "install_tools");
        assert_eq!(wire["platform"], "linux-x64");
        assert!(wire.get("rust_toolchain").is_none());
        let FromSupervisor::InstallTools { id: back, request } =
            serde_json::from_value(wire).unwrap()
        else {
            panic!("not a request");
        };
        assert_eq!((back, request.mise_lock.as_str()), (id, LOCK));

        let answer = ToSupervisor::ToolsInstalled {
            id,
            tools: vec![ToolOutcome {
                tool: "jq".into(),
                version: Some("1.7.1".into()),
                result: ToolResult::Installed,
            }],
            error: None,
        };
        let wire = serde_json::to_value(&answer).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "tools_installed", "id": id, "tools": [{"tool": "jq", "version": "1.7.1", "result": "installed"}]})
        );
        let ToSupervisor::ToolsInstalled { tools, error, .. } =
            serde_json::from_value(wire).unwrap()
        else {
            panic!("not an answer");
        };
        assert_eq!((tools.len(), error), (1, None));
    }
}
