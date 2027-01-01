//! Skills an owner defines (#403, ADR 23), which every one of their work sessions gets, and their REST API
//! (`docs/api.md`, "Skills"). A skill is in the open Agent Skills format: a directory named after it with a `SKILL.md`,
//! whose frontmatter gives its name and description, and any files it refers to, validated by the spec's rules. It's
//! written in Settings, or fetched from a directory of a repository, on GitHub or a Forgejo (ADR 40), at a pinned
//! commit; moving it to another commit is the owner's explicit change, which they see as a diff first, since its
//! scripts run in their pods. The runtime holds the files and the supervisor writes them where the session's agent
//! loads skills (`skills_dir`), at every start: the pod never fetches them.

use std::collections::BTreeMap;
use std::io::Read;

use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sloppod_contracts::forge::{RepoName, is_hosted};
use sloppod_contracts::{AgentAdapter, Skill, SkillFile};
use sloppod_forgejo::Forgejo;
use sloppod_protocol::api::SessionKind;
use sloppod_protocol::link::{is_skill_file_path, is_skill_name};
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, ApiResult, bad_request, not_found};
use crate::credentials::{Credentials, FORGEJO, token_reaches};
use crate::github::GitHubApp;
use crate::placement::WORKDIR;
use crate::users::User;

pub const SKILL_MD: &str = "SKILL.md";
/// The frontmatter fields the spec allows.
const FIELDS: &[&str] = &[
    "name",
    "description",
    "license",
    "allowed-tools",
    "metadata",
    "compatibility",
];
const MAX_DESCRIPTION: usize = 1024;
const MAX_COMPATIBILITY: usize = 500;
const MAX_FILES: usize = 500;
const MAX_SKILL_BYTES: usize = 4 << 20;
/// All of an owner's skills go to every session start over the supervisor link, so together they're kept small.
const MAX_OWNER_BYTES: usize = 8 << 20;
const MAX_SKILLS: usize = 50;
/// The largest repository archive fetched for a skill in it.
const MAX_ARCHIVE_BYTES: usize = 32 << 20;
/// The largest request that stores a skill: its files at the most, as JSON escapes text (control characters take six
/// bytes each) or base64 (four for three), with room for the rest.
const MAX_BODY_BYTES: usize = 6 * MAX_SKILL_BYTES + (1 << 20);

#[derive(Debug)]
pub enum SkillError {
    NotFound,
    Invalid(String),
    Conflict(String),
    Failed(anyhow::Error),
}

impl From<sqlx::Error> for SkillError {
    fn from(e: sqlx::Error) -> Self {
        SkillError::Failed(e.into())
    }
}

impl From<anyhow::Error> for SkillError {
    fn from(e: anyhow::Error) -> Self {
        SkillError::Failed(e)
    }
}

impl From<SkillError> for ApiError {
    fn from(e: SkillError) -> Self {
        match e {
            SkillError::NotFound => not_found(),
            SkillError::Invalid(message) => bad_request(message),
            SkillError::Conflict(message) => ApiError::conflict(message),
            SkillError::Failed(e) => e.into(),
        }
    }
}

type SkillResult<T> = Result<T, SkillError>;

fn invalid<T>(message: impl Into<String>) -> SkillResult<T> {
    Err(SkillError::Invalid(message.into()))
}

/// Takes `files` as a skill if they make one by the spec: a `SKILL.md` whose frontmatter has only the spec's fields,
/// a valid `name` (matching `dir`, the directory they came from, if any) and `description`, and paths that stay in
/// the skill's directory. Within the size limits.
pub fn validate(files: Vec<SkillFile>, dir: Option<&str>) -> SkillResult<Skill> {
    if files.len() > MAX_FILES {
        return invalid(format!("A skill has at most {MAX_FILES} files."));
    }
    let size: usize = files.iter().map(|f| f.content.len()).sum();
    if size > MAX_SKILL_BYTES {
        return invalid(format!(
            "A skill is at most {} MiB in all.",
            MAX_SKILL_BYTES >> 20
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for file in &files {
        if !is_skill_file_path(&file.path) {
            return invalid(format!(
                "`{}` isn't a path in the skill's directory.",
                file.path
            ));
        }
        if !seen.insert(file.path.as_str()) {
            return invalid(format!("`{}` is there twice.", file.path));
        }
    }
    // A file where another needs a directory couldn't be written into the pod.
    for file in &files {
        let mut parent = file.path.as_str();
        while let Some((dir, _)) = parent.rsplit_once('/') {
            if seen.contains(dir) {
                return invalid(format!(
                    "`{dir}` is a file, so `{}` can't be in it.",
                    file.path
                ));
            }
            parent = dir;
        }
    }
    let Some(skill_md) = files.iter().find(|f| f.path == SKILL_MD) else {
        return invalid("A skill needs a SKILL.md.");
    };
    let Ok(text) = std::str::from_utf8(&skill_md.content) else {
        return invalid("SKILL.md isn't UTF-8 text.");
    };
    let fields = frontmatter(text)?;
    let unexpected: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| !FIELDS.contains(k))
        .collect();
    if !unexpected.is_empty() {
        return invalid(format!(
            "SKILL.md's frontmatter has fields the spec doesn't: {}. It allows {}.",
            unexpected.join(", "),
            FIELDS.join(", ")
        ));
    }
    let text_field = |key: &str| -> SkillResult<Option<String>> {
        match fields.get(key) {
            None => Ok(None),
            Some(serde_norway::Value::String(s)) => Ok(Some(s.trim().to_owned())),
            Some(_) => invalid(format!("`{key}` in SKILL.md's frontmatter isn't text.")),
        }
    };
    let Some(name) = text_field("name")? else {
        return invalid("SKILL.md's frontmatter has no `name`.");
    };
    if !is_skill_name(&name) {
        return invalid(format!(
            "`{name}` isn't a skill name: 1 to 64 lowercase letters, digits and hyphens, not starting or ending with \
             a hyphen, with no two in a row."
        ));
    }
    if let Some(dir) = dir
        && dir != name
    {
        return invalid(format!(
            "The skill is named `{name}`, but its directory is `{dir}`: the spec has them match."
        ));
    }
    let description = text_field("description")?.unwrap_or_default();
    if description.is_empty() || description.chars().count() > MAX_DESCRIPTION {
        return invalid(format!(
            "SKILL.md's frontmatter needs a `description` of 1 to {MAX_DESCRIPTION} characters."
        ));
    }
    if let Some(compatibility) = text_field("compatibility")?
        && (compatibility.is_empty() || compatibility.chars().count() > MAX_COMPATIBILITY)
    {
        return invalid(format!(
            "`compatibility` is 1 to {MAX_COMPATIBILITY} characters."
        ));
    }
    text_field("license")?;
    text_field("allowed-tools")?;
    if let Some(metadata) = fields.get("metadata")
        && !matches!(metadata, serde_norway::Value::Mapping(_))
    {
        return invalid("`metadata` in SKILL.md's frontmatter is a mapping.");
    }
    let mut files = files;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Skill {
        name,
        description,
        files,
    })
}

/// The YAML between the `---` lines SKILL.md starts with, as a mapping.
fn frontmatter(text: &str) -> SkillResult<BTreeMap<String, serde_norway::Value>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    if lines.next().map(str::trim_end) != Some("---") {
        return invalid("SKILL.md starts with YAML frontmatter, between `---` lines.");
    }
    let mut yaml = String::new();
    let mut closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        yaml.push_str(line);
    }
    if !closed {
        return invalid("SKILL.md's frontmatter has no closing `---` line.");
    }
    match serde_norway::from_str(&yaml) {
        Ok(fields) => Ok(fields),
        Err(e) => invalid(format!(
            "SKILL.md's frontmatter isn't a YAML mapping of fields: {e}"
        )),
    }
}

/// Where a skill comes from in a repository: a directory (`""` for its root) at a commit. The repository is named whole:
/// `owner/name` on GitHub, `host/owner/name` on a Forgejo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSource {
    pub repo: String,
    #[serde(default)]
    pub path: String,
    pub commit: String,
}

/// A directory in a repository as the skill's source names it: no `/` at either end, `""` for the root.
fn source_path(path: &str) -> SkillResult<String> {
    let path = path.trim().trim_matches('/');
    if !path.is_empty() && !is_skill_file_path(path) {
        return invalid(format!("`{path}` isn't a directory in the repository."));
    }
    Ok(path.to_owned())
}

/// What a skill is fetched from: the owner's GitHub App, or one of their tokens on the Forgejo the repository is on.
pub enum Source {
    GitHub(std::sync::Arc<GitHubApp>),
    Forgejo(std::sync::Arc<Forgejo>),
}

impl Source {
    async fn commit_of(&self, repo: &str, reference: &str) -> anyhow::Result<Option<String>> {
        match self {
            Source::GitHub(github) => github.commit_of(repo, reference).await,
            Source::Forgejo(forgejo) => Ok(forgejo.commit_at(repo, reference).await?),
        }
    }

    async fn tarball(&self, repo: &str, sha: &str) -> anyhow::Result<Vec<u8>> {
        match self {
            Source::GitHub(github) => github.tarball(repo, sha, MAX_ARCHIVE_BYTES).await,
            Source::Forgejo(forgejo) => forgejo.tarball(repo, sha, MAX_ARCHIVE_BYTES).await,
        }
    }

    fn unread_hint(&self) -> &'static str {
        match self {
            Source::GitHub(_) => "is the repository public, or the GitHub App on it?",
            Source::Forgejo(_) => "can the Forgejo token in Settings read it?",
        }
    }
}

/// What fetches a skill from `repo` for `owner`: their GitHub App, or on a Forgejo, one of their tokens for its host,
/// one that reaches the repository if they have one. A token is only used on its own host.
pub async fn source(credentials: &Credentials, owner: &str, repo: &str) -> SkillResult<Source> {
    let repo = repo.trim();
    let Some(name) = RepoName::parse(repo) else {
        return invalid(not_a_repository(repo));
    };
    let Some(host) = name.host else {
        let github = credentials.github(owner).await.map_err(|e| {
            tracing::info!(%owner, error = %e, "no GitHub client to fetch a skill with");
            SkillError::Invalid(
                "Fetching a skill from GitHub needs a GitHub App in Settings.".into(),
            )
        })?;
        return Ok(Source::GitHub(github));
    };
    let tokens: Vec<_> = credentials
        .repository_tokens(owner)
        .await?
        .into_iter()
        .filter(|t| {
            t.kind == FORGEJO
                && t.config("host")
                    .is_some_and(|h| h.eq_ignore_ascii_case(host))
        })
        .collect();
    let Some(token) = tokens
        .iter()
        .find(|t| token_reaches(t, repo).is_some())
        .or(tokens.first())
    else {
        return invalid(format!(
            "Fetching a skill from {host} needs a Forgejo token for it in Settings."
        ));
    };
    Ok(Source::Forgejo(credentials.forgejo_client(token).await?))
}

fn not_a_repository(repo: &str) -> String {
    format!("`{repo}` isn't a repository: owner/name on GitHub, or host/owner/name on a Forgejo.")
}

/// Fetches the skill in `path` of `repo` at `reference` (a branch, tag or commit), with the commit it named.
pub async fn fetch(
    source: &Source,
    repo: &str,
    path: &str,
    reference: &str,
) -> SkillResult<(GitSource, Skill)> {
    let repo = repo.trim();
    let Some(name) = RepoName::parse(repo) else {
        return invalid(not_a_repository(repo));
    };
    if is_hosted(repo) != matches!(source, Source::Forgejo(_)) {
        return invalid(format!("{repo} isn't on the forge this fetches from."));
    }
    let path = source_path(path)?;
    let reference = match reference.trim() {
        "" => "HEAD",
        reference => reference,
    };
    let Some(commit) = source.commit_of(repo, reference).await? else {
        return invalid(format!(
            "sloppod finds no `{reference}` in {repo}: {}",
            source.unread_hint()
        ));
    };
    let archive = source
        .tarball(repo, &commit)
        .await
        .with_context(|| format!("fetching {repo} at {commit}"))?;
    let inside = path.clone();
    let files = tokio::task::spawn_blocking(move || extract(&archive, &inside))
        .await
        .context("reading the archive")??;
    if files.is_empty() {
        return invalid(format!(
            "{repo} has no files in `{}` at {}.",
            if path.is_empty() { "/" } else { &path },
            &commit[..7]
        ));
    }
    let dir = match path.rsplit_once('/') {
        Some((_, last)) => last,
        None if path.is_empty() => name
            .path
            .split_once('/')
            .map_or(name.path, |(_, name)| name),
        None => &path,
    };
    let skill = validate(files, Some(dir))?;
    Ok((
        GitSource {
            repo: repo.to_owned(),
            path,
            commit,
        },
        skill,
    ))
}

/// The regular files under `path` in a forge's tarball (whose entries are all in one top directory), relative to it.
fn extract(archive: &[u8], path: &str) -> SkillResult<Vec<SkillFile>> {
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let unreadable =
        |e: std::io::Error| SkillError::Failed(anyhow::anyhow!("reading the archive: {e}"));
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut files = Vec::new();
    let mut size = 0;
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let full = entry
            .path()
            .map_err(unreadable)?
            .to_string_lossy()
            .into_owned();
        let Some(relative) = full
            .split_once('/')
            .and_then(|(_, inside)| inside.strip_prefix(&prefix))
        else {
            continue;
        };
        if !is_skill_file_path(relative) {
            continue;
        }
        let relative = relative.to_owned();
        size += entry.header().size().map_err(unreadable)? as usize;
        if size > MAX_SKILL_BYTES || files.len() >= MAX_FILES {
            return invalid(format!(
                "The skill is over {} MiB or {MAX_FILES} files.",
                MAX_SKILL_BYTES >> 20
            ));
        }
        let executable = entry.header().mode().map_err(unreadable)? & 0o111 != 0;
        let mut content = Vec::new();
        entry.read_to_end(&mut content).map_err(unreadable)?;
        files.push(SkillFile {
            path: relative,
            content,
            executable,
        });
    }
    Ok(files)
}

/// How a file differs between two versions of a skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub path: String,
    pub status: ChangeStatus,
    /// A text file's change, as a unified diff of its lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    /// A file that isn't text: its size in bytes before and after (`None` where it isn't there).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sizes: Option<(Option<usize>, Option<usize>)>,
    /// Whether it's executable now, when that changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeStatus {
    Added,
    Removed,
    Changed,
}

/// What changes between two versions of a skill, file by file: a text file's lines, another's size, and whether
/// it's executable.
pub fn diff(old: &[SkillFile], new: &[SkillFile]) -> Vec<Change> {
    let by_path = |files: &[SkillFile]| -> BTreeMap<String, (Vec<u8>, bool)> {
        files
            .iter()
            .map(|f| (f.path.clone(), (f.content.clone(), f.executable)))
            .collect()
    };
    let (old, new) = (by_path(old), by_path(new));
    let mut paths: Vec<&String> = old.keys().chain(new.keys()).collect();
    paths.sort();
    paths.dedup();
    let mut changes = Vec::new();
    for path in paths {
        let (before, after) = (old.get(path), new.get(path));
        if before == after {
            continue;
        }
        let status = match (before, after) {
            (None, _) => ChangeStatus::Added,
            (_, None) => ChangeStatus::Removed,
            _ => ChangeStatus::Changed,
        };
        let executable = match (before, after) {
            (Some((_, b)), Some((_, a))) if b != a => Some(*a),
            (None, Some((_, true))) => Some(true),
            _ => None,
        };
        let (b, a) = (
            before.map(|(c, _)| c.as_slice()),
            after.map(|(c, _)| c.as_slice()),
        );
        let (mut patch, mut sizes) = (None, None);
        if b != a {
            match (
                b.map(std::str::from_utf8).transpose(),
                a.map(std::str::from_utf8).transpose(),
            ) {
                (Ok(b), Ok(a)) => {
                    let name = |side: &str, there: bool| {
                        if there {
                            format!("{side}/{path}")
                        } else {
                            "/dev/null".to_owned()
                        }
                    };
                    patch = Some(
                        diffy::DiffOptions::new()
                            .set_original_filename(name("a", b.is_some()))
                            .set_modified_filename(name("b", a.is_some()))
                            .create_patch(b.unwrap_or_default(), a.unwrap_or_default())
                            .to_string(),
                    );
                }
                _ => sizes = Some((b.map(<[u8]>::len), a.map(<[u8]>::len))),
            }
        }
        changes.push(Change {
            path: path.clone(),
            status,
            patch,
            sizes,
            executable,
        });
    }
    changes
}

/// A skill as the API gives it.
#[derive(Debug, Clone, Serialize)]
pub struct SkillInfo {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    /// Where it came from: absent for one written in Settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<GitSource>,
    pub files: Vec<FileInfo>,
    /// The agents whose sessions go without it, and why.
    pub refused: Vec<Refusal>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub path: String,
    pub size: usize,
    pub executable: bool,
}

pub fn file_infos(files: &[SkillFile]) -> Vec<FileInfo> {
    files
        .iter()
        .map(|f| FileInfo {
            path: f.path.clone(),
            size: f.content.len(),
            executable: f.executable,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub agent: String,
    pub reason: String,
}

/// Why `agent` can't take `skill`, if it can't.
fn refusal(agent: &dyn AgentAdapter, skill: &Skill) -> Option<String> {
    match agent.skills_dir(WORKDIR) {
        None => Some(format!("{} doesn't load skills.", agent.agent())),
        Some(_) => agent.refuses_skill(skill),
    }
}

/// A stored skill.
#[derive(Debug, Clone)]
pub struct Stored {
    pub id: Uuid,
    pub skill: Skill,
    pub git: Option<GitSource>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Stored {
    fn info(&self, agents: &crate::adapter::Agents) -> SkillInfo {
        let mut names: Vec<&str> = agents.names().collect();
        names.sort_unstable();
        let refused = names
            .into_iter()
            .filter_map(|name| {
                Some(Refusal {
                    agent: name.to_owned(),
                    reason: refusal(agents.get(name)?.as_ref(), &self.skill)?,
                })
            })
            .collect();
        SkillInfo {
            id: self.id,
            name: self.skill.name.clone(),
            description: self.skill.description.clone(),
            git: self.git.clone(),
            files: file_infos(&self.skill.files),
            refused,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct SkillRow {
    id: Uuid,
    name: String,
    description: String,
    repo: Option<String>,
    path: Option<String>,
    commit_sha: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// The owner's skills by name, or just the one with `id`.
pub async fn stored(db: &PgPool, owner: &str, id: Option<Uuid>) -> sqlx::Result<Vec<Stored>> {
    let rows: Vec<SkillRow> = sqlx::query_as(
        "select id, name, description, repo, path, commit_sha, created_at, updated_at from skills \
         where owner = $1 and ($2::uuid is null or id = $2) order by name",
    )
    .bind(owner)
    .bind(id)
    .fetch_all(db)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let files: Vec<(Uuid, String, Vec<u8>, bool)> = sqlx::query_as(
        "select skill_id, path, content, executable from skill_files where skill_id = any($1) order by path",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    let mut by_skill: BTreeMap<Uuid, Vec<SkillFile>> = BTreeMap::new();
    for (skill, path, content, executable) in files {
        by_skill.entry(skill).or_default().push(SkillFile {
            path,
            content,
            executable,
        });
    }
    Ok(rows
        .into_iter()
        .map(|row| Stored {
            id: row.id,
            git: match (row.repo, row.path, row.commit_sha) {
                (Some(repo), Some(path), Some(commit)) => Some(GitSource { repo, path, commit }),
                _ => None,
            },
            skill: Skill {
                name: row.name,
                description: row.description,
                files: by_skill.remove(&row.id).unwrap_or_default(),
            },
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
        .collect())
}

/// Stores `skill` as the owner's, new or (with `id`) in place of the one they have, all its files replaced.
pub async fn save(
    db: &PgPool,
    owner: &str,
    id: Option<Uuid>,
    skill: &Skill,
    git: Option<&GitSource>,
) -> SkillResult<Uuid> {
    Ok(save_for(db, owner, id, skill, git, None).await?.0)
}

/// The skill `proposal` saved, if it was carried out.
pub async fn saved_by(db: &PgPool, proposal: Uuid) -> sqlx::Result<Option<Uuid>> {
    Ok(
        sqlx::query_as::<_, (Uuid,)>("select skill_id from skill_proposals where proposal = $1")
            .bind(proposal)
            .fetch_optional(db)
            .await?
            .map(|(id,)| id),
    )
}

/// Saves a skill as `save` does, for `proposal` when one carries it out: its receipt is written with the skill, and
/// one already there (it was carried out before a restart) is answered with, changing nothing, so what the owner did
/// to the skill since stands. Says whether it saved.
pub async fn save_for(
    db: &PgPool,
    owner: &str,
    id: Option<Uuid>,
    skill: &Skill,
    git: Option<&GitSource>,
    proposal: Option<Uuid>,
) -> SkillResult<(Uuid, bool)> {
    let mut tx = db.begin().await?;
    // One owner's saves one at a time, so two can't each find room for themselves and together go over.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('sloppod.skills:' || $1, 0))")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    if let Some(proposal) = proposal {
        let saved: Option<(Uuid,)> =
            sqlx::query_as("select skill_id from skill_proposals where proposal = $1")
                .bind(proposal)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((saved,)) = saved {
            return Ok((saved, false));
        }
    }
    if let Some(id) = id {
        let theirs: Option<(Uuid,)> =
            sqlx::query_as("select id from skills where id = $1 and owner = $2")
                .bind(id)
                .bind(owner)
                .fetch_optional(&mut *tx)
                .await?;
        if theirs.is_none() {
            return Err(SkillError::NotFound);
        }
    }
    let (others, other_bytes): (i64, Option<i64>) = sqlx::query_as(
        "select count(distinct s.id), sum(length(f.content))::bigint from skills s \
         left join skill_files f on f.skill_id = s.id where s.owner = $1 and ($2::uuid is null or s.id <> $2)",
    )
    .bind(owner)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if id.is_none() && others as usize >= MAX_SKILLS {
        return invalid(format!("You can have at most {MAX_SKILLS} skills."));
    }
    let size: usize = skill.files.iter().map(|f| f.content.len()).sum();
    if other_bytes.unwrap_or(0) as usize + size > MAX_OWNER_BYTES {
        return invalid(format!(
            "Your skills are at most {} MiB together: every session start carries them.",
            MAX_OWNER_BYTES >> 20
        ));
    }
    let taken: Option<(Uuid,)> =
        sqlx::query_as("select id from skills where owner = $1 and name = $2")
            .bind(owner)
            .bind(&skill.name)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((other,)) = taken
        && Some(other) != id
    {
        return Err(SkillError::Conflict(format!(
            "You have a skill named `{}` already.",
            skill.name
        )));
    }
    let (repo, path, commit) = match git {
        Some(g) => (Some(&g.repo), Some(&g.path), Some(&g.commit)),
        None => (None, None, None),
    };
    let id = match id {
        Some(id) => {
            let updated = sqlx::query(
                "update skills set name = $3, description = $4, repo = $5, path = $6, commit_sha = $7, \
                 updated_at = now() where id = $1 and owner = $2",
            )
            .bind(id)
            .bind(owner)
            .bind(&skill.name)
            .bind(&skill.description)
            .bind(repo)
            .bind(path)
            .bind(commit)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 0 {
                return Err(SkillError::NotFound);
            }
            sqlx::query("delete from skill_files where skill_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            id
        }
        None => {
            let id = Uuid::now_v7();
            sqlx::query(
                "insert into skills (id, owner, name, description, repo, path, commit_sha) \
                 values ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(id)
            .bind(owner)
            .bind(&skill.name)
            .bind(&skill.description)
            .bind(repo)
            .bind(path)
            .bind(commit)
            .execute(&mut *tx)
            .await?;
            id
        }
    };
    for file in &skill.files {
        sqlx::query(
            "insert into skill_files (skill_id, path, content, executable) values ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(&file.path)
        .bind(&file.content)
        .bind(file.executable)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(proposal) = proposal {
        sqlx::query("insert into skill_proposals (proposal, skill_id) values ($1, $2)")
            .bind(proposal)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((id, true))
}

pub async fn delete(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("delete from skills where id = $1 and owner = $2")
            .bind(id)
            .bind(owner)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

/// What the supervisor writes for a session's agent: its owner's skills for a work session (sub-sessions included),
/// none for a review or utility session, so what an earlier start wrote goes. `None` for an agent that doesn't load
/// skills, or when the skills can't be read, which leaves what's in the pod as it was.
pub async fn for_launch(
    db: &PgPool,
    agent: &dyn AgentAdapter,
    owner: &str,
    kind: SessionKind,
    session: Uuid,
) -> Option<sloppod_protocol::link::Skills> {
    let dir = agent.skills_dir(WORKDIR)?;
    let stored = match kind {
        SessionKind::Work => match stored(db, owner, None).await {
            Ok(stored) => stored,
            Err(e) => {
                tracing::warn!(%session, error = %e, "reading the owner's skills");
                return None;
            }
        },
        SessionKind::Review | SessionKind::Utility => Vec::new(),
    };
    let skills = stored
        .into_iter()
        .filter(|s| match agent.refuses_skill(&s.skill) {
            Some(reason) => {
                tracing::info!(%session, skill = %s.skill.name, %reason, "leaving out a skill the agent can't take");
                false
            }
            None => true,
        })
        .map(|s| sloppod_protocol::link::Skill {
            name: s.skill.name,
            files: s
                .skill
                .files
                .into_iter()
                .map(|f| sloppod_protocol::link::SkillFile {
                    path: f.path,
                    content_b64: base64::engine::general_purpose::STANDARD.encode(f.content),
                    executable: f.executable,
                })
                .collect(),
        })
        .collect();
    Some(sloppod_protocol::link::Skills { dir, skills })
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/skills", get(list_skills).post(create_skill))
        .route("/skills/fetch", post(fetch_preview))
        .route(
            "/skills/{id}",
            get(get_skill).put(replace_skill).delete(delete_skill),
        )
        .layer(body_limit())
}

/// Room for a skill at its largest in a request that stores it, over axum's default of 2 MiB.
fn body_limit() -> axum::extract::DefaultBodyLimit {
    axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES)
}

/// A file as the API takes and gives it: its content as text, or base64 for one that isn't UTF-8.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiFile {
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_b64: Option<String>,
    #[serde(default)]
    executable: bool,
}

impl ApiFile {
    pub fn from_file(file: SkillFile) -> Self {
        let (content, content_b64) = match String::from_utf8(file.content) {
            Ok(text) => (Some(text), None),
            Err(e) => (
                None,
                Some(base64::engine::general_purpose::STANDARD.encode(e.into_bytes())),
            ),
        };
        ApiFile {
            path: file.path,
            content,
            content_b64,
            executable: file.executable,
        }
    }

    pub fn into_file(self) -> SkillResult<SkillFile> {
        let content = match (self.content, self.content_b64) {
            (Some(text), None) => text.into_bytes(),
            (None, Some(b64)) => match base64::engine::general_purpose::STANDARD.decode(b64) {
                Ok(bytes) => bytes,
                Err(_) => return invalid(format!("`{}`'s content_b64 isn't base64.", self.path)),
            },
            _ => {
                return invalid(format!(
                    "`{}` needs its content, as `content` or `content_b64`.",
                    self.path
                ));
            }
        };
        Ok(SkillFile {
            path: self.path.trim().to_owned(),
            content,
            executable: self.executable,
        })
    }
}

/// A skill to store: its files as written in Settings, or a pinned commit of a repository's directory.
#[derive(Debug, Deserialize)]
struct SkillBody {
    files: Option<Vec<ApiFile>>,
    git: Option<GitSource>,
}

#[derive(Debug, Deserialize)]
struct FetchBody {
    repo: String,
    #[serde(default)]
    path: String,
    #[serde(default, rename = "ref")]
    reference: String,
    /// The skill it would replace, to diff against.
    #[serde(default)]
    skill: Option<Uuid>,
}

#[derive(Debug, Serialize)]
struct Fetched {
    git: GitSource,
    name: String,
    description: String,
    files: Vec<FileInfo>,
    skill_md: String,
    /// What changes from the skill it would replace, when one was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    changes: Option<Vec<Change>>,
}

pub fn is_commit(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The skill a body describes, fetched at its pinned commit when it's from a repository.
async fn skill_from(
    state: &AppState,
    owner: &str,
    body: SkillBody,
) -> SkillResult<(Skill, Option<GitSource>)> {
    match (body.files, body.git) {
        (Some(files), None) => {
            let files = files
                .into_iter()
                .map(ApiFile::into_file)
                .collect::<SkillResult<Vec<_>>>()?;
            Ok((validate(files, None)?, None))
        }
        (None, Some(git)) => {
            if !is_commit(&git.commit) {
                return invalid("A skill from a repository is pinned to a commit: its full SHA.");
            }
            let from = source(&state.credentials, owner, &git.repo).await?;
            let (source, skill) = fetch(&from, &git.repo, &git.path, &git.commit).await?;
            if !source.commit.eq_ignore_ascii_case(&git.commit) {
                return invalid(format!("`{}` isn't a commit in {}.", git.commit, git.repo));
            }
            Ok((skill, Some(source)))
        }
        _ => invalid("A skill is either `files` or `git`."),
    }
}

async fn one(state: &AppState, owner: &str, id: Uuid) -> ApiResult<Stored> {
    stored(&state.db, owner, Some(id))
        .await?
        .pop()
        .ok_or_else(not_found)
}

async fn list_skills(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let skills: Vec<SkillInfo> = stored(&state.db, &user, None)
        .await?
        .iter()
        .map(|s| s.info(&state.agents))
        .collect();
    Ok(Json(skills))
}

#[derive(Serialize)]
struct SkillWithContents {
    #[serde(flatten)]
    info: SkillInfo,
    contents: Vec<ApiFile>,
}

async fn get_skill(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let skill = one(&state, &user, id).await?;
    let info = skill.info(&state.agents);
    let contents = skill
        .skill
        .files
        .into_iter()
        .map(ApiFile::from_file)
        .collect();
    Ok(Json(SkillWithContents { info, contents }))
}

async fn create_skill(
    State(state): State<AppState>,
    User(user): User,
    Json(body): Json<SkillBody>,
) -> ApiResult<impl IntoResponse> {
    let (skill, git) = skill_from(&state, &user, body).await?;
    let id = save(&state.db, &user, None, &skill, git.as_ref()).await?;
    let saved = one(&state, &user, id).await?;
    Ok((StatusCode::CREATED, Json(saved.info(&state.agents))))
}

async fn replace_skill(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<SkillBody>,
) -> ApiResult<impl IntoResponse> {
    one(&state, &user, id).await?;
    let (skill, git) = skill_from(&state, &user, body).await?;
    save(&state.db, &user, Some(id), &skill, git.as_ref()).await?;
    Ok(Json(one(&state, &user, id).await?.info(&state.agents)))
}

async fn delete_skill(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    if !delete(&state.db, &user, id).await? {
        return Err(not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn fetch_preview(
    State(state): State<AppState>,
    User(user): User,
    Json(body): Json<FetchBody>,
) -> ApiResult<impl IntoResponse> {
    let current = match body.skill {
        Some(id) => Some(one(&state, &user, id).await?),
        None => None,
    };
    let from = source(&state.credentials, &user, &body.repo).await?;
    let (git, skill) = fetch(&from, &body.repo, &body.path, &body.reference).await?;
    let skill_md = skill
        .files
        .iter()
        .find(|f| f.path == SKILL_MD)
        .map(|f| String::from_utf8_lossy(&f.content).into_owned())
        .unwrap_or_default();
    Ok(Json(Fetched {
        changes: current.map(|c| diff(&c.skill.files, &skill.files)),
        files: file_infos(&skill.files),
        name: skill.name,
        description: skill.description,
        skill_md,
        git,
    }))
}

#[cfg(test)]
mod tests;
