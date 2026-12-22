//! A session's tools from the tool store (ADR 12): the store is mounted read-only, mise finds its versions through
//! `MISE_SHARED_INSTALL_DIRS`, and at start the supervisor asks the runtime's installer for the repository's locked
//! tools rather than installing them into the session's volume. Tools the store doesn't take by design (other backends,
//! tool options) install into the session's own volume instead, locked and verified; tools refused for cause aren't
//! installed at all, and the session is told why, per tool.
//!
//! Rust can't use the store's `RUSTUP_HOME` as it is: rustup writes into it even for a toolchain it has. So the session
//! has its own `RUSTUP_HOME` with links to the store's toolchains, and its own `CARGO_HOME` (at the path the installer
//! used, where the store's `rust/<version>` links point) with rustup's proxies linked to the store's rustup. A version
//! the store lacks then installs into the session's own `RUSTUP_HOME`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use anyhow::Context;
use sloppod_protocol::tool_store::{
    InstallRequest, RUSTUP_BIN, RUSTUP_DIR, Refusal, SESSION_ENV, ToolOutcome, ToolResult,
};
use tokio::sync::oneshot;
use uuid::Uuid;

/// The names rustup answers to as a proxy, which a session's `CARGO_HOME/bin` links to the store's rustup.
const PROXIES: &[&str] = &[
    "rustup",
    "cargo",
    "cargo-clippy",
    "cargo-fmt",
    "cargo-miri",
    "clippy-driver",
    "rls",
    "rust-analyzer",
    "rust-gdb",
    "rust-gdbgui",
    "rust-lldb",
    "rustc",
    "rustdoc",
    "rustfmt",
];

/// The files a `mise.toml` can be, in the order mise reads them: a tool in a later one overrides an earlier one's.
pub const MISE_CONFIGS: &[&str] = &[
    ".mise/config.toml",
    "mise/config.toml",
    "mise.toml",
    ".mise.toml",
];

/// Where the store is mounted, when the runtime gives the session one.
pub fn mounted() -> Option<PathBuf> {
    std::env::var_os(SESSION_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// The session's own rustup and cargo homes, in `home`.
pub fn rustup_home(home: &Path) -> PathBuf {
    home.join(".rustup")
}

pub fn cargo_home(home: &Path) -> PathBuf {
    home.join(".cargo")
}

/// What mise is given as the store: a link to the session's view of it (see [`build_view`]).
pub fn view_path(home: &Path) -> PathBuf {
    home.join(".local/share/sloppod/tool-store")
}

/// What the session's environment needs to use the store.
pub fn env(home: &Path) -> Vec<(String, String)> {
    vec![
        (
            "MISE_SHARED_INSTALL_DIRS".into(),
            view_path(home).display().to_string(),
        ),
        (
            "RUSTUP_HOME".into(),
            rustup_home(home).display().to_string(),
        ),
        ("CARGO_HOME".into(), cargo_home(home).display().to_string()),
        // The installer doesn't fetch packslip tools' skills, and a mise that would counts the store's copies as
        // incomplete and installs them into the session's own volume again.
        ("MISE_SKILLS_FETCH".into(), "0".into()),
    ]
}

/// The directory mise installs `tool` (a `mise.toml` name or a backend, e.g. `sops` or `aqua:getsops/sops`) under, in
/// an installs directory such as the store: its name in kebab case, without core's prefix.
pub fn install_dir(tool: &str) -> PathBuf {
    use heck::ToKebabCase;
    PathBuf::from(tool.strip_prefix("core:").unwrap_or(tool).to_kebab_case())
}

/// For each tool of `request` that `mise.toml` names other than by its backend (`sops` for `aqua:getsops/sops`): the
/// directory mise looks for it under, and the one the installer installed it under, which it names by the backend. The
/// session's view links the first to the second ([`build_view`]).
pub fn aliases(request: &InstallRequest) -> Vec<(PathBuf, PathBuf)> {
    let Ok(entries) =
        sloppod_protocol::tool_store::lock_entries(&request.mise_lock, &request.platform)
    else {
        return Vec::new();
    };
    // Only the tools the repository's config names: a lock entry left over from one it dropped isn't one of its tools.
    let config: toml::Table = toml::from_str(&request.mise_toml).unwrap_or_default();
    let named = config.get("tools").and_then(|t| t.as_table());
    let mut aliases: Vec<(PathBuf, PathBuf)> = entries
        .iter()
        .filter(|(tool, _)| named.is_some_and(|t| t.contains_key(tool.as_str())))
        .flat_map(|(tool, entries)| {
            entries
                .iter()
                .filter_map(|e| e.backend.as_deref())
                .map(|backend| (install_dir(tool), install_dir(backend)))
        })
        .filter(|(named, installed)| named != installed)
        .collect();
    aliases.sort();
    aliases.dedup();
    aliases
}

/// Makes the session's view of the store: links to everything in it but the entries in `hidden` (`<tool dir>/<version>`,
/// e.g. `jq/1.7.1`), which mise then doesn't see. That's how a store entry the installer refused (one upstream has since
/// replaced) stays out of the session's reach rather than running from the store anyway. A tool directory with nothing
/// hidden is one link, so versions installed into it later show; one with something hidden is a directory of links,
/// without the hidden versions and the aliases (`latest`, `1`) that point at them. The view is replaced whole, through
/// a link swapped in at once. Each of `aliases` (as [`aliases`] gives them) links the name mise looks for a tool under
/// to the view's entry for the directory the installer installed it under, so what that leaves out stays out.
pub fn build_view(
    store: &Path,
    home: &Path,
    hidden: &[PathBuf],
    aliases: &[(PathBuf, PathBuf)],
) -> anyhow::Result<()> {
    let link = view_path(home);
    let parent = link.parent().expect("the view is in a directory");
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let name = format!("tool-store-{}", Uuid::new_v4().simple());
    let view = parent.join(&name);
    std::fs::create_dir(&view)?;
    let symlink = |target: &Path, at: &Path| {
        std::os::unix::fs::symlink(target, at).with_context(|| format!("linking {}", at.display()))
    };
    for entry in std::fs::read_dir(store).with_context(|| format!("reading {}", store.display()))? {
        let entry = entry?;
        let tool = PathBuf::from(entry.file_name());
        let versions: Vec<_> = hidden
            .iter()
            .filter_map(|h| h.strip_prefix(&tool).ok())
            .filter(|v| v.components().count() == 1)
            .collect();
        if versions.is_empty() || !entry.file_type()?.is_dir() {
            symlink(&entry.path(), &view.join(&tool))?;
            continue;
        }
        std::fs::create_dir(view.join(&tool))?;
        for version in std::fs::read_dir(entry.path())? {
            let version = version?;
            let at = PathBuf::from(version.file_name());
            // An alias is a link to `./<version>`.
            let points_to = std::fs::read_link(version.path())
                .ok()
                .map(|t| t.strip_prefix(".").map(Path::to_owned).unwrap_or(t));
            if versions.contains(&at.as_path())
                || points_to.is_some_and(|t| versions.contains(&t.as_path()))
            {
                continue;
            }
            symlink(&version.path(), &view.join(&tool).join(&at))?;
        }
    }
    for (named, installed) in aliases {
        let at = view.join(named);
        if view.join(installed).exists() && at.symlink_metadata().is_err() {
            symlink(installed, &at)?;
        }
    }
    let swap = parent.join(format!("{name}.link"));
    symlink(Path::new(&name), &swap)?;
    std::fs::rename(&swap, &link).with_context(|| format!("replacing {}", link.display()))?;
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let old = entry.file_name();
        if old.to_string_lossy() != name && generated(&old.to_string_lossy()) {
            let path = entry.path();
            let removed = if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(e) = removed {
                tracing::warn!(path = %path.display(), error = %e, "removing an old view of the tool store");
            }
        }
    }
    Ok(())
}

/// Whether `name` is one [`build_view`] makes: a view (`tool-store-<uuid>`) or the link it swaps in (`<view>.link`).
fn generated(name: &str) -> bool {
    let name = name.strip_suffix(".link").unwrap_or(name);
    name.strip_prefix("tool-store-")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Links the store's rust toolchains into the session's own `RUSTUP_HOME`, and rustup's proxies in its `CARGO_HOME`
/// to the store's rustup. What the session has of its own (a toolchain it installed, its own rustup) stays, and so do
/// links that are already there; links to toolchains the store no longer has go. Run again after each install, as new
/// toolchains land in the store while a session runs.
pub fn link_rust(store: &Path, home: &Path) -> anyhow::Result<()> {
    let rustup = store.join(RUSTUP_BIN);
    let store_toolchains = store.join(RUSTUP_DIR).join("toolchains");
    if !rustup.exists() || !store_toolchains.is_dir() {
        return Ok(());
    }
    let own = rustup_home(home);
    let toolchains = own.join("toolchains");
    std::fs::create_dir_all(&toolchains)
        .with_context(|| format!("creating {}", toolchains.display()))?;
    for entry in std::fs::read_dir(&store_toolchains)? {
        let entry = entry?;
        let link = toolchains.join(entry.file_name());
        if link.symlink_metadata().is_err() {
            std::os::unix::fs::symlink(entry.path(), &link)
                .with_context(|| format!("linking {}", link.display()))?;
        }
    }
    for entry in std::fs::read_dir(&toolchains)? {
        let path = entry?.path();
        if let Ok(target) = std::fs::read_link(&path)
            && target.starts_with(store)
            && !target.exists()
        {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    let settings = own.join("settings.toml");
    let store_settings = store.join(RUSTUP_DIR).join("settings.toml");
    if !settings.exists() && store_settings.exists() {
        std::fs::copy(&store_settings, &settings)
            .with_context(|| format!("copying {}", store_settings.display()))?;
    }
    let bin = cargo_home(home).join("bin");
    std::fs::create_dir_all(&bin).with_context(|| format!("creating {}", bin.display()))?;
    for name in PROXIES {
        let link = bin.join(name);
        if link.symlink_metadata().is_err() {
            std::os::unix::fs::symlink(&rustup, &link)
                .with_context(|| format!("linking {}", link.display()))?;
        }
    }
    Ok(())
}

/// The request for the tools of the repository checked out at `dir`, which has a `mise.lock`. Its `mise.toml` is the
/// `[tools]` of every config file there, merged as mise reads them; the runtime reads nothing else of it.
pub fn request(dir: &Path, platform: &str) -> anyhow::Result<InstallRequest> {
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name)).with_context(|| format!("reading {name}"))
    };
    // `.tool-versions` first: mise reads it before, and below, every `mise.toml`.
    let mut tools = match std::fs::read_to_string(dir.join(".tool-versions")) {
        Ok(file) => tool_versions(&file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e).context("reading .tool-versions"),
    };
    for name in MISE_CONFIGS.iter().filter(|name| dir.join(name).is_file()) {
        let config: toml::Table =
            toml::from_str(&read(name)?).with_context(|| format!("{name} doesn't parse"))?;
        match config.get("tools") {
            Some(toml::Value::Table(more)) => tools.extend(more.clone()),
            Some(_) => anyhow::bail!("{name}'s `tools` isn't a table"),
            None => {}
        }
    }
    let rust_toolchain = dir.join("rust-toolchain.toml");
    Ok(InstallRequest {
        mise_toml: toml::to_string(&toml::Table::from_iter([(
            "tools".to_owned(),
            toml::Value::Table(tools),
        )]))?,
        mise_lock: read("mise.lock")?,
        platform: platform.to_owned(),
        rust_toolchain: rust_toolchain
            .is_file()
            .then(|| read("rust-toolchain.toml"))
            .transpose()?,
    })
}

/// A `.tool-versions` file's tools as `[tools]` has them: `tool version...` per line, with `#` comments.
fn tool_versions(file: &str) -> toml::Table {
    let mut tools = toml::Table::new();
    for line in file.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let Some(tool) = words.next() else {
            continue;
        };
        let versions: Vec<toml::Value> = words.map(|v| toml::Value::String(v.to_owned())).collect();
        let value = match <[_; 1]>::try_from(versions) {
            Ok([one]) => one,
            Err(versions) if versions.is_empty() => continue,
            Err(versions) => toml::Value::Array(versions),
        };
        tools.insert(tool.to_owned(), value);
    }
    tools
}

/// How the session is told of `outcome`'s tool: `tool@version`, or the tool alone when the outcome has no version.
pub fn spec(outcome: &ToolOutcome) -> String {
    match &outcome.version {
        Some(version) => format!("{}@{version}", outcome.tool),
        None => outcome.tool.clone(),
    }
}

/// Whether the store refused a version of `tool` for cause, so mise isn't to install it into the session's volume.
fn refused_for_cause(tools: &[ToolOutcome], tool: &str) -> bool {
    tools
        .iter()
        .any(|t| t.tool == tool && matches!(t.result, ToolResult::Refused { .. }) && !not_taken(t))
}

/// Whether `outcome`'s tool installs into the session's own volume: the store doesn't take it by design
/// (`Refusal::Unsupported`: other backends, tool options), and refused no version of it for cause: most of those
/// would fail there too, and a broken store should show (ADR 12).
fn installs_locally(tools: &[ToolOutcome], outcome: &ToolOutcome) -> bool {
    not_taken(outcome) && !refused_for_cause(tools, &outcome.tool)
}

/// The tools that install into the session's own volume ([`installs_locally`]), as [`spec`]s, each once.
pub fn local_installs(tools: &[ToolOutcome]) -> Vec<String> {
    let mut specs = Vec::new();
    for outcome in tools.iter().filter(|t| installs_locally(tools, t)) {
        let spec = spec(outcome);
        if !specs.contains(&spec) {
            specs.push(spec);
        }
    }
    specs
}

/// What `mise install` is given as `MISE_ENABLE_TOOLS` to install the [`local_installs`] into the session's volume:
/// the repository's tools but those refused for cause. mise then installs them from the repository's config as it
/// would without a store: their versions locked (refusing a lock entry the config no longer asks for), lazy tools left
/// for their first use, and the tools the store served there as their dependencies (a `go:` tool needs go) without
/// installing them again. `None` when nothing installs locally.
pub fn local_enabled_tools(tools: &[ToolOutcome]) -> Option<String> {
    if !tools.iter().any(|t| installs_locally(tools, t)) {
        return None;
    }
    let mut names: Vec<&str> = Vec::new();
    for outcome in tools {
        if refused_for_cause(tools, &outcome.tool) {
            continue;
        }
        // mise matches names without a tool's options (`tool[opt=x]`), and splits the list at commas.
        let name = outcome.tool.split('[').next().unwrap_or_default();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    Some(names.join(","))
}

/// Gives the session a rustup of its own in its `CARGO_HOME`, a copy of the store's, in place of [`link_rust`]'s link
/// to it, when the store doesn't take a rust version the repository asks for and mise installs it into the session's
/// volume: rustup writes next to itself as it installs (its proxies, its self-update), which the read-only store
/// refuses. A rustup the session has of its own already stays.
pub fn own_rustup(store: &Path, home: &Path, tools: &[ToolOutcome]) -> anyhow::Result<()> {
    if !tools
        .iter()
        .any(|t| installs_locally(tools, t) && matches!(t.tool.as_str(), "rust" | "core:rust"))
    {
        return Ok(());
    }
    let store_rustup = store.join(RUSTUP_BIN);
    let own = cargo_home(home).join("bin").join("rustup");
    if std::fs::read_link(&own).ok() != Some(store_rustup.clone()) {
        return Ok(());
    }
    let partial = own.with_extension("partial");
    std::fs::copy(&store_rustup, &partial)
        .with_context(|| format!("copying {}", store_rustup.display()))?;
    std::fs::rename(&partial, &own).with_context(|| format!("replacing {}", own.display()))?;
    Ok(())
}

/// What the session is told of an answer: nothing when every tool is there, else why each that isn't, isn't.
/// `local_failure` is why installing the [`local_installs`] into the session's volume failed, if it did.
pub fn report(
    tools: &[ToolOutcome],
    error: Option<&str>,
    local_failure: Option<&str>,
) -> Option<String> {
    if let Some(error) = error {
        return Some(format!(
            "the tool store didn't install the repository's tools, so the session starts without them: {error}"
        ));
    }
    let mut missing: Vec<String> = Vec::new();
    for outcome in tools {
        let ToolResult::Refused { reason, detail } = &outcome.result else {
            continue;
        };
        if installs_locally(tools, outcome) {
            continue;
        }
        let line = format!("{}: {} ({detail})", spec(outcome), reason_text(*reason));
        if !missing.contains(&line) {
            missing.push(line);
        }
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!(
            "some of the repository's tools weren't installed, so the session starts without them: {}",
            missing.join("; ")
        ));
    }
    // mise's error names the tools that failed; the others may have installed, or be lazy and wait for first use.
    if let Some(e) = local_failure {
        parts.push(format!(
            "installing the tools the tool store doesn't take ({}) into the session's volume failed, so some of them \
             may be missing: {e}",
            local_installs(tools).join(", ")
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Where the session keeps the last answer it was given whole, for [`kept`].
fn answer_path(home: &Path) -> PathBuf {
    home.join(".local/share/sloppod/tool-answer.json")
}

/// A [`settled`] answer, with the request it answered.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptAnswer {
    request: InstallRequest,
    tools: Vec<ToolOutcome>,
    /// The runtime's build that gave it, when it refused a tool as not taken: which tools the store takes changes with
    /// the runtime, so such an answer holds only under that build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<String>,
}

fn not_taken(outcome: &ToolOutcome) -> bool {
    matches!(
        outcome.result,
        ToolResult::Refused {
            reason: Refusal::Unsupported,
            ..
        }
    )
}

/// Whether the same request would get the same answer from the same runtime: every tool served from the store, or
/// refused as one the store doesn't take, which depends on the request and the runtime's rules alone. Any other refusal
/// may go another way when asked again.
fn settled(tools: &[ToolOutcome]) -> bool {
    tools
        .iter()
        .all(|t| not_taken(t) || matches!(t.result, ToolResult::Installed | ToolResult::InStore))
}

/// The build a kept answer with `tools` is bound to, under the runtime's `build`: none when it refused nothing as not
/// taken. `Err` when it has to be bound to one and there's none to bind it to.
fn bound_to(tools: &[ToolOutcome], build: Option<&str>) -> Result<Option<String>, ()> {
    if !tools.iter().any(not_taken) {
        return Ok(None);
    }
    build.map(|b| Some(b.to_owned())).ok_or(())
}

/// Keeps the answer the runtime of build `build` gave to `request` on the session's volume when it's [`settled`], so a
/// wake with the same request needn't ask again ([`kept`]); otherwise forgets any kept one, so the next start asks.
pub fn keep(
    home: &Path,
    request: &InstallRequest,
    build: Option<&str>,
    tools: &[ToolOutcome],
    error: Option<&str>,
) {
    let path = answer_path(home);
    let kept = match bound_to(tools, build) {
        Ok(build) if error.is_none() && settled(tools) => Some(KeptAnswer {
            request: request.clone(),
            tools: tools.to_vec(),
            build,
        }),
        _ => None,
    };
    let written = match kept {
        Some(kept) => serde_json::to_vec(&kept)
            .map_err(anyhow::Error::from)
            .and_then(|json| {
                std::fs::create_dir_all(path.parent().expect("in a directory"))?;
                let partial = path.with_extension("json.partial");
                std::fs::write(&partial, json)?;
                std::fs::rename(&partial, &path)?;
                Ok(())
            }),
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        },
    };
    if let Err(e) = written {
        tracing::warn!(error = format!("{e:#}"), "keeping the tool store's answer");
    }
}

/// The answer an earlier start was given to this same `request`, when it was [`settled`], it refused nothing as not
/// taken or the runtime is still of the build that gave it (`build`), and the store at `store` still records each tool
/// it served as installed. A wake then needn't wait on the runtime, nor on its installer when the installer's kept locks
/// have aged (ADR 12, 2026-12-21): the session keeps the tools it was served, which the store never removes or replaces.
pub fn kept(
    home: &Path,
    store: &Path,
    request: &InstallRequest,
    build: Option<&str>,
) -> Option<Vec<ToolOutcome>> {
    let kept: KeptAnswer = serde_json::from_slice(&std::fs::read(answer_path(home)).ok()?).ok()?;
    if &kept.request != request
        || !settled(&kept.tools)
        || bound_to(&kept.tools, build).ok()? != kept.build
    {
        return None;
    }
    let entries =
        sloppod_protocol::tool_store::lock_entries(&request.mise_lock, &request.platform).ok()?;
    let recorded = kept
        .tools
        .iter()
        .filter(|outcome| matches!(outcome.result, ToolResult::Installed | ToolResult::InStore))
        .all(|outcome| {
            entries
                .get(&outcome.tool)
                .into_iter()
                .flatten()
                .filter_map(|raw| raw.entry())
                .find(|entry| Some(&entry.version) == outcome.version.as_ref())
                .is_some_and(|entry| {
                    sloppod_protocol::tool_store::record_path(store, &entry).is_file()
                })
        });
    recorded.then_some(kept.tools)
}

fn reason_text(reason: Refusal) -> &'static str {
    match reason {
        Refusal::NotLocked => "not locked",
        Refusal::LockDisagrees => "its lock disagrees with upstream",
        Refusal::StoreDiffers => "the store's copy differs from upstream",
        Refusal::Unsupported => "the store doesn't take it",
        Refusal::Failed => "installing it failed",
    }
}

/// An answer from the runtime: each tool's outcome, or why there are none.
pub type Answer = (Vec<ToolOutcome>, Option<String>);

/// Requests sent and waiting for their answer, which the link's reader hands over by id.
static WAITING: LazyLock<Mutex<HashMap<Uuid, oneshot::Sender<Answer>>>> =
    LazyLock::new(Default::default);

/// Waits for the answer to the request `id`, which is to be sent next.
pub fn expect(id: Uuid) -> Waiting {
    let (tx, rx) = oneshot::channel();
    WAITING.lock().expect("waiting lock").insert(id, tx);
    Waiting { id, rx }
}

/// Hands an answer to whoever waits for it; one nobody waits for (its wait ended) is dropped.
pub fn answered(id: Uuid, tools: Vec<ToolOutcome>, error: Option<String>) {
    if let Some(tx) = WAITING.lock().expect("waiting lock").remove(&id) {
        let _ = tx.send((tools, error));
    }
}

pub struct Waiting {
    id: Uuid,
    rx: oneshot::Receiver<Answer>,
}

impl Waiting {
    /// The answer, or why there's none within `within`.
    pub async fn answer(mut self, within: std::time::Duration) -> Answer {
        match tokio::time::timeout(within, &mut self.rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => (Vec::new(), Some("the request was dropped".to_owned())),
            Err(_) => (
                Vec::new(),
                Some(format!(
                    "no answer from the runtime within {} minutes",
                    within.as_secs() / 60
                )),
            ),
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.lock().expect("waiting lock").remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sloppod-tools-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A store as the installer leaves it: a toolchain, rustup's settings and the kept rustup.
    fn store(root: &Path) -> PathBuf {
        let store = root.join("store");
        let toolchain = store
            .join(RUSTUP_DIR)
            .join("toolchains/1.90.0-x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(toolchain.join("bin")).unwrap();
        std::fs::write(
            store.join(RUSTUP_DIR).join("settings.toml"),
            "version = \"12\"\nprofile = \"minimal\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(store.join(RUSTUP_BIN).parent().unwrap()).unwrap();
        std::fs::write(store.join(RUSTUP_BIN), "rustup").unwrap();
        store
    }

    #[test]
    fn the_sessions_rust_homes_link_to_the_stores_toolchains_and_rustup() {
        let root = scratch();
        let store = store(&root);
        let home = root.join("home");
        link_rust(&store, &home).unwrap();

        let link = rustup_home(&home).join("toolchains/1.90.0-x86_64-unknown-linux-gnu");
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            store
                .join(RUSTUP_DIR)
                .join("toolchains/1.90.0-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            std::fs::read_to_string(rustup_home(&home).join("settings.toml")).unwrap(),
            "version = \"12\"\nprofile = \"minimal\"\n",
            "a copy, which the session's rustup may change"
        );
        assert!(
            !rustup_home(&home)
                .join("settings.toml")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        for proxy in ["cargo", "rustc", "rustup", "rustfmt", "cargo-clippy"] {
            assert_eq!(
                std::fs::read_link(cargo_home(&home).join("bin").join(proxy)).unwrap(),
                store.join(RUSTUP_BIN),
                "{proxy}"
            );
        }
    }

    #[test]
    fn linking_again_adds_new_toolchains_and_keeps_the_sessions_own() {
        let root = scratch();
        let store = store(&root);
        let home = root.join("home");
        link_rust(&store, &home).unwrap();

        // The session installed one the store lacked, and changed its settings.
        let own = rustup_home(&home).join("toolchains/nightly-x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(rustup_home(&home).join("settings.toml"), "mine").unwrap();
        // The store got another, and lost the first.
        let added = store
            .join(RUSTUP_DIR)
            .join("toolchains/1.91.0-x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(&added).unwrap();
        std::fs::remove_dir_all(
            store
                .join(RUSTUP_DIR)
                .join("toolchains/1.90.0-x86_64-unknown-linux-gnu"),
        )
        .unwrap();
        link_rust(&store, &home).unwrap();

        let toolchains = rustup_home(&home).join("toolchains");
        assert_eq!(
            std::fs::read_link(toolchains.join("1.91.0-x86_64-unknown-linux-gnu")).unwrap(),
            added
        );
        assert!(
            toolchains
                .join("1.90.0-x86_64-unknown-linux-gnu")
                .symlink_metadata()
                .is_err(),
            "a link to a toolchain the store no longer has goes"
        );
        assert!(own.is_dir() && !own.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            std::fs::read_to_string(rustup_home(&home).join("settings.toml")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn a_store_without_rust_links_nothing() {
        let root = scratch();
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let home = root.join("home");
        link_rust(&store, &home).unwrap();
        assert!(!home.exists());
    }

    #[test]
    fn the_environment_points_mise_at_the_view_and_rust_at_the_sessions_homes() {
        let env: HashMap<_, _> = env(Path::new("/workspace/home")).into_iter().collect();
        assert_eq!(
            env["MISE_SHARED_INSTALL_DIRS"],
            "/workspace/home/.local/share/sloppod/tool-store"
        );
        assert_eq!(env["RUSTUP_HOME"], "/workspace/home/.rustup");
        // Where the installer's was, so the store's `rust/<version>` links point into it.
        assert_eq!(env["CARGO_HOME"], "/workspace/home/.cargo");
        assert_eq!(env["MISE_SKILLS_FETCH"], "0");
    }

    /// A store's tool directory as mise leaves it: versions, aliases to them and its backend file.
    fn tool(store: &Path, dir: &str, versions: &[&str], aliases: &[(&str, &str)]) {
        let dir = store.join(dir);
        for version in versions {
            std::fs::create_dir_all(dir.join(version)).unwrap();
        }
        std::fs::write(dir.join(".mise.backend.toml"), "short = \"x\"\n").unwrap();
        for (alias, to) in aliases {
            std::os::unix::fs::symlink(format!("./{to}"), dir.join(alias)).unwrap();
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_view_leaves_out_the_entries_the_installer_refused() {
        let root = scratch();
        let store = root.join("store");
        tool(&store, "jq", &["1.7.1"], &[("latest", "1.7.1")]);
        tool(
            &store,
            "github-burnt-sushi-ripgrep",
            &["14.1.0", "14.1.1"],
            &[("14", "14.1.1"), ("14.1", "14.1.1"), ("latest", "14.1.1")],
        );
        std::fs::write(store.join(".mise-installs.toml"), "").unwrap();
        let home = root.join("home");

        build_view(&store, &home, &[], &[]).unwrap();
        let view = view_path(&home);
        assert_eq!(
            names(&view),
            [".mise-installs.toml", "github-burnt-sushi-ripgrep", "jq"]
        );
        assert_eq!(
            std::fs::read_link(view.join("jq")).unwrap(),
            store.join("jq")
        );

        build_view(
            &store,
            &home,
            &[PathBuf::from("github-burnt-sushi-ripgrep/14.1.1")],
            &[],
        )
        .unwrap();
        let rg = view.join("github-burnt-sushi-ripgrep");
        assert!(!rg.symlink_metadata().unwrap().is_symlink());
        assert_eq!(names(&rg), [".mise.backend.toml", "14.1.0"]);
        assert_eq!(
            std::fs::read_link(rg.join("14.1.0")).unwrap(),
            store.join("github-burnt-sushi-ripgrep/14.1.0")
        );
        assert_eq!(
            std::fs::read_link(view.join("jq")).unwrap(),
            store.join("jq")
        );
        // The earlier view went when this one replaced it.
        let views: Vec<_> = names(view.parent().unwrap())
            .into_iter()
            .filter(|n| n.starts_with("tool-store-"))
            .collect();
        assert_eq!(views.len(), 1, "{views:?}");
    }

    #[test]
    fn install_dirs_are_named_as_mise_names_them() {
        // What mise 2026.12 makes of each, read off its installs directory.
        for (tool, dir) in [
            ("aqua:getsops/sops", "aqua-getsops-sops"),
            ("aqua:FiloSottile/age", "aqua-filo-sottile-age"),
            ("github:XAMPPRocky/tokei", "github-xampp-rocky-tokei"),
            (
                "github:theseus-rs/postgresql-binaries",
                "github-theseus-rs-postgresql-binaries",
            ),
            ("gitlab:gitlab-org/cli", "gitlab-gitlab-org-cli"),
            ("github:a.b/c.d", "github-a-b-c-d"),
            ("core:node", "node"),
            ("sops", "sops"),
        ] {
            assert_eq!(install_dir(tool), PathBuf::from(dir), "{tool}");
        }
    }

    /// A tool `mise.toml` names by its short name is found under that name, which mise looks for, in the directory the
    /// installer named by its backend; one named by its backend, or core's, needs nothing. What the view leaves out of
    /// the installer's directory, it leaves out under the short name too.
    #[test]
    fn a_tool_named_short_is_found_under_its_backends_directory() {
        let request = InstallRequest {
            mise_toml:
                "[tools]\nsops = \"3.13.3\"\n\"github:cli/cli\" = \"2.62.0\"\nnode = \"24.1.0\"\n"
                    .into(),
            mise_lock: r#"
[[tools.sops]]
version = "3.13.3"
backend = "aqua:getsops/sops"
[[tools.sops]]
version = "3.12.0"
backend = "aqua:getsops/sops"
[[tools."github:cli/cli"]]
version = "2.62.0"
backend = "github:cli/cli"
[[tools.node]]
version = "24.1.0"
backend = "core:node"
[[tools.age]]
version = "1.4.0"
backend = "aqua:FiloSottile/age"
"#
            .into(),
            platform: "linux-x64".into(),
            rust_toolchain: None,
        };
        let aliases = aliases(&request);
        // age is only in the lock, left over from a tool the config no longer names.
        assert_eq!(
            aliases,
            [(PathBuf::from("sops"), PathBuf::from("aqua-getsops-sops"))]
        );

        let root = scratch();
        let store = root.join("store");
        tool(&store, "aqua-getsops-sops", &["3.13.3", "3.12.0"], &[]);
        let home = root.join("home");
        build_view(&store, &home, &[], &aliases).unwrap();
        let view = view_path(&home);
        assert_eq!(
            std::fs::canonicalize(view.join("sops/3.13.3")).unwrap(),
            std::fs::canonicalize(store.join("aqua-getsops-sops/3.13.3")).unwrap()
        );

        build_view(
            &store,
            &home,
            &[PathBuf::from("aqua-getsops-sops/3.12.0")],
            &aliases,
        )
        .unwrap();
        assert!(view.join("sops/3.13.3").exists());
        assert!(!view.join("sops/3.12.0").exists());
    }

    #[test]
    fn only_the_views_it_made_are_cleared() {
        let root = scratch();
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let home = root.join("home");
        let parent = view_path(&home).parent().unwrap().to_owned();
        std::fs::create_dir_all(parent.join("tool-store-mine")).unwrap();
        build_view(&store, &home, &[], &[]).unwrap();
        build_view(&store, &home, &[], &[]).unwrap();
        let names = names(&parent);
        assert!(names.contains(&"tool-store-mine".to_owned()), "{names:?}");
        assert_eq!(
            names.len(),
            3,
            "the link, the current view and what it didn't make: {names:?}"
        );
        assert!(!generated("tool-store-mine"));
        assert!(generated(&format!(
            "tool-store-{}",
            Uuid::new_v4().simple()
        )));
        assert!(generated(&format!(
            "tool-store-{}.link",
            Uuid::new_v4().simple()
        )));
    }

    #[test]
    fn the_request_takes_tool_versions_below_every_mise_toml() {
        let dir = scratch();
        std::fs::write(dir.join("mise.lock"), "lockfile_version = 4\n").unwrap();
        std::fs::write(
            dir.join(".tool-versions"),
            "# pinned\njq 1.6\nyq 4.44.1 4.40.0  # two\n\nshellcheck 0.10.0\n",
        )
        .unwrap();
        let only = request(&dir, "linux-x64").unwrap();
        assert_eq!(
            toml::from_str::<toml::Table>(&only.mise_toml).unwrap(),
            toml::from_str::<toml::Table>(
                "[tools]\njq = \"1.6\"\nyq = [\"4.44.1\", \"4.40.0\"]\nshellcheck = \"0.10.0\"\n"
            )
            .unwrap()
        );
        std::fs::write(dir.join("mise.toml"), "[tools]\njq = \"1.7.1\"\n").unwrap();
        let both = request(&dir, "linux-x64").unwrap();
        let tools: toml::Table = toml::from_str(&both.mise_toml).unwrap();
        assert_eq!(tools["tools"]["jq"].as_str(), Some("1.7.1"));
        assert_eq!(tools["tools"]["shellcheck"].as_str(), Some("0.10.0"));
    }
    #[test]
    fn the_request_merges_the_tools_of_every_config_as_mise_reads_them() {
        let dir = scratch();
        std::fs::write(dir.join("mise.toml"), "[tools]\njq = \"1.7\"\n").unwrap();
        std::fs::write(dir.join("mise.lock"), "lockfile_version = 4\n").unwrap();
        let request = request(&dir, "linux-x64").unwrap();
        assert_eq!(
            request,
            InstallRequest {
                mise_toml: "[tools]\njq = \"1.7\"\n".into(),
                mise_lock: "lockfile_version = 4\n".into(),
                platform: "linux-x64".into(),
                rust_toolchain: None,
            }
        );

        // `mise.toml` overrides `.mise/config.toml`'s jq, and `.mise.toml` overrides both (as `mise ls` shows).
        std::fs::create_dir(dir.join(".mise")).unwrap();
        std::fs::write(
            dir.join(".mise/config.toml"),
            "[settings]\nexperimental = true\n[tools]\njq = \"1.6\"\nyq = \"4.44.1\"\n",
        )
        .unwrap();
        std::fs::write(dir.join(".mise.toml"), "[tools]\nnode = \"26\"\n").unwrap();
        std::fs::write(
            dir.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.90.0\"\n",
        )
        .unwrap();
        let request = super::request(&dir, "linux-x64").unwrap();
        let tools: toml::Table = toml::from_str(&request.mise_toml).unwrap();
        assert_eq!(
            tools,
            toml::from_str::<toml::Table>(
                "[tools]\njq = \"1.7\"\nnode = \"26\"\nyq = \"4.44.1\"\n"
            )
            .unwrap()
        );
        assert_eq!(
            request.rust_toolchain.as_deref(),
            Some("[toolchain]\nchannel = \"1.90.0\"\n")
        );
    }

    #[test]
    fn a_refused_tool_is_reported_with_why_and_installed_ones_are_not() {
        let tools = vec![
            ToolOutcome {
                tool: "node".into(),
                version: Some("26.15.0".into()),
                result: ToolResult::InStore,
            },
            ToolOutcome {
                tool: "jq".into(),
                version: Some("1.7.1".into()),
                result: ToolResult::Installed,
            },
        ];
        assert_eq!(report(&tools, None, None), None);

        let mut refused = tools.clone();
        refused.push(ToolOutcome::refused(
            "github:cli/cli",
            Some("2.62.0"),
            Refusal::LockDisagrees,
            "checksum: the session's lock has sha256:a, upstream sha256:b",
        ));
        refused.push(ToolOutcome::refused(
            "npm:prettier",
            None,
            Refusal::Unsupported,
            "npm tools aren't in the store",
        ));
        refused.push(ToolOutcome::refused(
            "github:kubevirt/kubevirt",
            Some("1.10.0"),
            Refusal::Unsupported,
            "it has tool options",
        ));
        // The store doesn't take npm:prettier or kubevirt; they installed into the session's volume.
        assert_eq!(
            report(&refused, None, None).unwrap(),
            "some of the repository's tools weren't installed, so the session starts without them: \
             github:cli/cli@2.62.0: its lock disagrees with upstream (checksum: the session's lock has sha256:a, \
             upstream sha256:b)"
        );
        assert_eq!(
            report(&refused, None, Some("mise install failed: no lock entry")).unwrap(),
            "some of the repository's tools weren't installed, so the session starts without them: \
             github:cli/cli@2.62.0: its lock disagrees with upstream (checksum: the session's lock has sha256:a, \
             upstream sha256:b); installing the tools the tool store doesn't take (npm:prettier, \
             github:kubevirt/kubevirt@1.10.0) into the session's volume failed, so some of them may be missing: \
             mise install failed: no lock entry"
        );
        assert_eq!(
            report(&refused[4..], None, Some("jq: no lock entry")).unwrap(),
            "installing the tools the tool store doesn't take (github:kubevirt/kubevirt@1.10.0) into the session's \
             volume failed, so some of them may be missing: jq: no lock entry",
            "a failed install alone isn't reported as tools missing"
        );
        assert_eq!(report(&refused[3..], None, None), None);
        assert_eq!(
            report(&[], Some("the tool installer gave no answer"), None).unwrap(),
            "the tool store didn't install the repository's tools, so the session starts without them: the tool \
             installer gave no answer"
        );
    }

    #[test]
    fn only_tools_the_store_doesnt_take_install_into_the_sessions_volume() {
        let refused = |tool: &str, version: Option<&str>, reason| {
            ToolOutcome::refused(tool, version, reason, "why")
        };
        let tools = vec![
            ToolOutcome {
                tool: "node".into(),
                version: Some("26.15.0".into()),
                result: ToolResult::InStore,
            },
            ToolOutcome {
                tool: "jq".into(),
                version: Some("1.7.1".into()),
                result: ToolResult::Installed,
            },
            refused("npm:prettier", None, Refusal::Unsupported),
            refused(
                "github:kubevirt/kubevirt",
                Some("1.10.0"),
                Refusal::Unsupported,
            ),
            refused("rust", Some("1.90.0"), Refusal::Unsupported),
            refused("rust", Some("1.90.0"), Refusal::Unsupported),
            refused("ripgrep", None, Refusal::NotLocked),
            refused("github:cli/cli", Some("2.62.0"), Refusal::LockDisagrees),
            refused("gh", Some("2.62.0"), Refusal::StoreDiffers),
            refused("fd", Some("10.2.0"), Refusal::Failed),
        ];
        assert_eq!(
            local_installs(&tools),
            [
                "npm:prettier",
                "github:kubevirt/kubevirt@1.10.0",
                "rust@1.90.0"
            ]
        );
        assert_eq!(
            local_enabled_tools(&tools).as_deref(),
            Some("node,jq,npm:prettier,github:kubevirt/kubevirt,rust"),
            "mise installs from the config, with the store's tools there for dependencies, and none refused for cause"
        );
        assert_eq!(local_enabled_tools(&tools[..2]), None, "nothing to install");

        let mut with_options = tools[..2].to_vec();
        with_options.push(refused("http:thing[a=1,b=2]", None, Refusal::Unsupported));
        // A tool with a version the store doesn't take and another it refuses for cause isn't installed locally.
        with_options.push(refused("go", Some("1.25.0"), Refusal::Unsupported));
        with_options.push(refused("go", Some("1.24.0"), Refusal::LockDisagrees));
        assert_eq!(
            local_enabled_tools(&with_options).as_deref(),
            Some("node,jq,http:thing")
        );
        assert_eq!(local_installs(&with_options), ["http:thing[a=1,b=2]"]);
        assert_eq!(
            report(&with_options, None, None).unwrap(),
            "some of the repository's tools weren't installed, so the session starts without them: \
             go@1.25.0: the store doesn't take it (why); go@1.24.0: its lock disagrees with upstream (why)"
        );
    }

    #[test]
    fn rust_the_store_doesnt_take_installs_with_a_rustup_the_session_owns() {
        let root = scratch();
        let store = store(&root);
        let home = root.join("home");
        link_rust(&store, &home).unwrap();
        let rustup = cargo_home(&home).join("bin/rustup");
        let served = [ToolOutcome {
            tool: "rust".into(),
            version: Some("1.90.0".into()),
            result: ToolResult::InStore,
        }];
        own_rustup(&store, &home, &served).unwrap();
        assert_eq!(
            std::fs::read_link(&rustup).unwrap(),
            store.join(RUSTUP_BIN),
            "nothing to install"
        );

        let not_taken = [ToolOutcome::refused(
            "rust",
            Some("1.90.0"),
            Refusal::Unsupported,
            "it has tool options",
        )];
        own_rustup(&store, &home, &not_taken).unwrap();
        let meta = rustup.symlink_metadata().unwrap();
        assert!(meta.is_file(), "a copy, which rustup may write beside");
        assert_eq!(std::fs::read_to_string(&rustup).unwrap(), "rustup");
        assert_eq!(
            std::fs::read_link(cargo_home(&home).join("bin/cargo")).unwrap(),
            store.join(RUSTUP_BIN),
            "the proxies stay until rustup replaces them"
        );

        // It stays the session's: neither copied again nor linked over.
        std::fs::write(&rustup, "updated").unwrap();
        own_rustup(&store, &home, &not_taken).unwrap();
        link_rust(&store, &home).unwrap();
        assert_eq!(std::fs::read_to_string(&rustup).unwrap(), "updated");
    }

    #[tokio::test]
    async fn an_answer_reaches_its_request_and_a_late_one_is_dropped() {
        let id = Uuid::new_v4();
        let waiting = expect(id);
        answered(Uuid::new_v4(), Vec::new(), Some("someone else's".into()));
        answered(id, Vec::new(), Some("mine".into()));
        let (_, error) = waiting.answer(std::time::Duration::from_secs(5)).await;
        assert_eq!(error.as_deref(), Some("mine"));

        let id = Uuid::new_v4();
        let (tools, error) = expect(id)
            .answer(std::time::Duration::from_millis(10))
            .await;
        assert!(tools.is_empty());
        assert!(error.unwrap().starts_with("no answer from the runtime"));
        answered(id, Vec::new(), None);
        assert!(!WAITING.lock().unwrap().contains_key(&id));
    }

    fn jq_request(version: &str) -> InstallRequest {
        InstallRequest {
            mise_toml: "[tools]\njq = \"1\"\n".to_owned(),
            mise_lock: format!(
                "[[tools.jq]]\nversion = \"{version}\"\nbackend = \"aqua:jqlang/jq\"\n\
                 [tools.jq.\"platforms.linux-x64\"]\nchecksum = \"sha256:aaa\"\nurl = \"https://example.com/jq\"\n"
            ),
            platform: "linux-x64".to_owned(),
            rust_toolchain: None,
        }
    }

    fn jq(version: &str, result: ToolResult) -> Vec<ToolOutcome> {
        vec![ToolOutcome {
            tool: "jq".to_owned(),
            version: Some(version.to_owned()),
            result,
        }]
    }

    /// A store whose installer recorded jq `version` as installed.
    fn store_with_jq(root: &Path, version: &str) -> PathBuf {
        let store = root.join("store");
        let request = jq_request(version);
        let entry = sloppod_protocol::tool_store::lock_entries(&request.mise_lock, "linux-x64")
            .unwrap()["jq"][0]
            .entry()
            .unwrap();
        let record = sloppod_protocol::tool_store::record_path(&store, &entry);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "{}").unwrap();
        store
    }

    #[test]
    fn a_wake_with_the_same_request_reuses_the_answer_that_served_every_tool() {
        let root = scratch();
        let (home, store) = (root.join("home"), store_with_jq(&root, "1.7.1"));
        let request = jq_request("1.7.1");
        assert_eq!(
            kept(&home, &store, &request, Some("1")),
            None,
            "nothing kept yet"
        );

        keep(
            &home,
            &request,
            Some("1"),
            &jq("1.7.1", ToolResult::InStore),
            None,
        );
        assert_eq!(
            kept(&home, &store, &request, Some("1")),
            Some(jq("1.7.1", ToolResult::InStore))
        );
        assert_eq!(
            kept(&home, &store, &jq_request("1.8.0"), Some("1")),
            None,
            "the repository's lock changed"
        );
        assert_eq!(
            kept(&home, &root.join("another-store"), &request, Some("1")),
            None,
            "the store doesn't record it"
        );
    }

    #[test]
    fn an_answer_that_refused_a_tool_or_failed_isnt_kept_and_forgets_the_last() {
        let root = scratch();
        let (home, store) = (root.join("home"), store_with_jq(&root, "1.7.1"));
        let request = jq_request("1.7.1");
        keep(
            &home,
            &request,
            Some("1"),
            &jq("1.7.1", ToolResult::Installed),
            None,
        );
        assert!(kept(&home, &store, &request, Some("1")).is_some());

        let refused = jq(
            "1.7.1",
            ToolResult::Refused {
                reason: Refusal::Failed,
                detail: "no".to_owned(),
            },
        );
        keep(&home, &request, Some("1"), &refused, None);
        assert_eq!(kept(&home, &store, &request, Some("1")), None);

        keep(
            &home,
            &request,
            Some("1"),
            &jq("1.7.1", ToolResult::InStore),
            None,
        );
        keep(
            &home,
            &request,
            Some("1"),
            &[],
            Some("no answer from the runtime"),
        );
        assert_eq!(kept(&home, &store, &request, Some("1")), None);
    }

    #[test]
    fn a_tool_the_store_doesnt_take_is_kept_and_still_installs_into_the_volume() {
        let root = scratch();
        let (home, store) = (root.join("home"), store_with_jq(&root, "1.7.1"));
        let request = jq_request("1.7.1");
        let mut tools = jq("1.7.1", ToolResult::InStore);
        tools.push(ToolOutcome {
            tool: "npm:prettier".to_owned(),
            version: Some("3.0.0".to_owned()),
            result: ToolResult::Refused {
                reason: Refusal::Unsupported,
                detail: "npm".to_owned(),
            },
        });
        keep(&home, &request, Some("1"), &tools, None);
        let again = kept(&home, &store, &request, Some("1")).expect("kept");
        assert_eq!(again, tools);
        assert_eq!(
            local_installs(&again),
            ["npm:prettier@3.0.0"],
            "the wake still installs it into the volume"
        );
        assert_eq!(
            kept(&home, &store, &request, Some("2")),
            None,
            "another runtime may take it into the store"
        );
        assert_eq!(kept(&home, &store, &request, None), None);

        keep(&home, &request, None, &tools, None);
        assert_eq!(
            kept(&home, &store, &request, None),
            None,
            "not kept without a build to bind it to"
        );
    }

    #[test]
    fn an_answer_that_served_every_tool_holds_across_runtime_builds() {
        let root = scratch();
        let (home, store) = (root.join("home"), store_with_jq(&root, "1.7.1"));
        let request = jq_request("1.7.1");
        keep(
            &home,
            &request,
            Some("1"),
            &jq("1.7.1", ToolResult::InStore),
            None,
        );
        assert!(kept(&home, &store, &request, Some("2")).is_some());
        assert!(kept(&home, &store, &request, None).is_some());
    }
}
