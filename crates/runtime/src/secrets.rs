//! Secrets a session needs (ADR 36): the agent asks with `request_secret`, the user types the values into a form of
//! their own, the browser seals them with the sealer's module, and only the sealed result comes back. The runtime looks
//! up the keys and checks the template when the agent asks, checks the result when it arrives, has the session's pod
//! write the file into its checkout, and then tells the agent. No secret's value ever passes through here.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use sloppod_contracts::SessionContext;
use sloppod_contracts::sealer::{
    DefaultBranch, DefaultBranchFile, Delivery, SealRequest, Sealer, SealingKeys, SecretField,
};
use sloppod_db::secrets::{self, NewSecretRequest, SecretRequestRow};
use sloppod_protocol::link::is_repo_file_path;
use uuid::Uuid;

use crate::api::{ApiResult, bad_request, not_found};
use crate::github::GitHubApp;
use crate::users::User;
use crate::{AppState, db};
use sloppod_base::api_error::{ApiError, failure_message};

pub const REQUEST: &str = "request_secret";
pub const WITHDRAW: &str = "withdraw_secret_request";

/// The most fields one request may have.
const FIELD_LIMIT: usize = 32;

/// The sealers the runtime has, by name: the built-ins register here as a plugin's would.
pub struct Sealers(Vec<Arc<dyn Sealer>>);

impl Sealers {
    pub fn builtin() -> Self {
        Self(sloppod_base::sealers::builtin())
    }

    fn get(&self, name: &str) -> Option<&Arc<dyn Sealer>> {
        self.0.iter().find(|s| s.manifest().name == name)
    }

    fn names(&self) -> Vec<String> {
        self.0.iter().map(|s| s.manifest().name).collect()
    }
}

/// Reads the default branch through the identity the session acts with on the repository: where a sealer's keys come
/// from, never the session's checkout.
struct GitHubDefaultBranch(Arc<GitHubApp>);

#[async_trait]
impl DefaultBranch for GitHubDefaultBranch {
    async fn read(&self, repo: &str, path: &str) -> sloppod_contracts::Result<DefaultBranchFile> {
        let (branch, commit, content) =
            self.0.default_branch_file(repo, path).await.map_err(|e| {
                sloppod_contracts::Error::new(format!("reading {path} on {repo}: {e:#}"))
            })?;
        Ok(DefaultBranchFile {
            branch,
            commit,
            content,
        })
    }
}

/// Whether a session has the secret tools: one that acts, a work session or a sub-session, with a repository it can
/// push to.
pub fn offered(context: &SessionContext) -> bool {
    context.role.acts() && context.writable_repos().next().is_some()
}

pub fn tools(sealers: &Sealers) -> Vec<Value> {
    vec![
        json!({
            "name": REQUEST,
            "description": "Ask the user for a secret your change needs (a password, a token, a key), sealed so only its destination can open it: the user types the values into a form of its own, their browser encrypts them, and you only ever get the sealed file, written into your checkout. Never ask for a secret in the chat or with `ask_user`. With `sops`, the file is a sops-encrypted file sealed to the age recipients of the creation rule in `.sops.yaml` on the repository's default branch that matches `path` (a repository without one needs it merged first). Write the file as `template`, with a placeholder `{{secret:NAME}}` as the whole of each secret value and a `fields` entry for each; for a Kubernetes Secret, `metadata` as it should be and each value under `stringData` (or base64-encoded under `data`) a placeholder, under a rule like `encrypted_regex: '^(data|stringData)$'`. No comments, anchors, aliases or tags, one document. sops encrypts every value the rule selects and its MAC covers the whole file, so get the public parts right now: changing anything in the file later, even its name or namespace, is a new request. It replaces the whole file, so a file with several values needs all of them. This returns at once; the user is shown the form, and a message starting \"sloppod: the user sealed the secret\" (or \"declined\") arrives later. The file is then in your checkout, uncommitted, for you to commit and push.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sealer": {"type": "string", "enum": sealers.names(), "description": "What seals it"},
                    "repo": {"type": "string", "description": "The repository the file goes in, owner/name; defaults to the only one you can push to"},
                    "path": {"type": "string", "description": "Where the sealed file goes, relative to the repository's root, e.g. `clusters/main/oauth.sops.yaml`; its extension gives the format (yaml or json)"},
                    "template": {"type": "string", "description": "The file's content, with `{{secret:NAME}}` as the whole of each secret value"},
                    "fields": {
                        "type": "array",
                        "description": "One per placeholder: what the form asks for",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "description": "The placeholder's NAME"},
                                "label": {"type": "string", "description": "A few words, e.g. `OAuth client secret`"},
                                "description": {"type": "string", "description": "Where the user finds it, e.g. `From the provider's console, under Credentials`"},
                                "multiline": {"type": "boolean", "description": "It takes several lines: a certificate, a key, a kubeconfig"},
                                "encoding": {"type": "string", "enum": ["plain", "base64"], "description": "`base64` where the file holds the value base64-encoded, as a Kubernetes Secret's `data` does; the user types it plain"},
                            },
                            "required": ["name", "label"],
                        },
                    },
                },
                "required": ["sealer", "path", "template", "fields"],
            },
        }),
        json!({
            "name": WITHDRAW,
            "description": "Take back a secret request you made with `request_secret` that no longer applies, saying why. The form closes for the user; nothing is sent to you.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "The request's id, from `request_secret`'s result"},
                    "reason": {"type": "string", "description": "Why it no longer applies; the user sees it"},
                },
                "required": ["id", "reason"],
            },
        }),
    ]
}

/// The format a path's extension gives.
fn format_of(path: &str) -> Option<&'static str> {
    let extension = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match extension.as_str() {
        "yaml" | "yml" => Some("yaml"),
        "json" => Some("json"),
        _ => None,
    }
}

fn fields_of(arguments: &Value) -> Result<Vec<SecretField>, String> {
    let fields: Vec<SecretField> =
        serde_json::from_value(arguments["fields"].clone()).map_err(|e| {
            format!(
                "`fields` is a list of {{name, label, description?, multiline?, encoding?}}: {e}"
            )
        })?;
    if fields.len() > FIELD_LIMIT {
        return Err(format!("ask for at most {FIELD_LIMIT} fields at once"));
    }
    for (i, field) in fields.iter().enumerate() {
        if field.label.trim().is_empty() || field.label.chars().count() > 200 {
            return Err(format!("field {} needs a label of a few words", field.name));
        }
        if field
            .description
            .as_ref()
            .is_some_and(|d| d.chars().count() > 1000)
        {
            return Err(format!(
                "keep field {}'s description under 1000 characters",
                field.name
            ));
        }
        if !matches!(field.encoding.as_str(), "plain" | "base64") {
            return Err(format!(
                "field {}'s encoding is `plain` or `base64`",
                field.name
            ));
        }
        if fields[..i].iter().any(|f| f.name == field.name) {
            return Err(format!("there are two fields named {}", field.name));
        }
    }
    Ok(fields)
}

/// What the agent asked for, checked: the keys from the sealer's source and the template against them. An error is
/// what the agent is told.
pub async fn ask(
    sealers: &Sealers,
    files: &dyn DefaultBranch,
    context: &SessionContext,
    arguments: &Value,
) -> Result<(String, SealRequest, Vec<SecretField>, SealingKeys), String> {
    let name = arguments["sealer"].as_str().unwrap_or_default();
    let sealer = sealers
        .get(name)
        .ok_or_else(|| format!("`sealer` is one of: {}", sealers.names().join(", ")))?;
    let manifest = sealer.manifest();
    let repo = crate::proposals::target_repo(context, arguments["repo"].as_str())
        .map_err(|e| e.0)?
        .repo
        .to_owned();
    let path = arguments["path"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if manifest.delivers == Delivery::File && !is_repo_file_path(&path) {
        return Err(
            "`path` is where the file goes, relative to the repository's root, and not under .git"
                .into(),
        );
    }
    let format = format_of(&path)
        .filter(|f| manifest.formats.iter().any(|m| m == f))
        .ok_or_else(|| {
            format!(
                "{name} seals {} files; give `path` one of their extensions",
                manifest.formats.join(" or ")
            )
        })?;
    let template = arguments["template"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .ok_or("give the file as `template`, with a placeholder for each secret value")?;
    let fields = fields_of(arguments)?;
    let request = SealRequest {
        repo,
        path,
        format: format.to_owned(),
        template: template.to_owned(),
    };
    let keys = sealer.keys(&request, files).await.map_err(|e| e.0)?;
    let placeholders = sealer.check(&request, &keys).map_err(|e| e.0)?;
    if let Some(missing) = placeholders
        .iter()
        .find(|p| !fields.iter().any(|f| &f.name == *p))
    {
        return Err(format!(
            "the placeholder {{{{secret:{missing}}}}} has no field"
        ));
    }
    if let Some(extra) = fields.iter().find(|f| !placeholders.contains(&f.name)) {
        return Err(format!(
            "the field {} has no placeholder in the template",
            extra.name
        ));
    }
    Ok((name.to_owned(), request, fields, keys))
}

/// `request_secret`: keeps the checked request for the user's form.
pub async fn request(
    state: &AppState,
    row: &db::SessionRow,
    arguments: &Value,
) -> Result<String, String> {
    let context = row.context();
    let repo =
        crate::proposals::target_repo(&context, arguments["repo"].as_str()).map_err(|e| e.0)?;
    let app = crate::proposals::github_for(&state.credentials, &context, repo.repo)
        .await
        .map_err(|e| e.0)?;
    let (sealer, request, fields, keys) = ask(
        &state.sealers,
        &GitHubDefaultBranch(app),
        &context,
        arguments,
    )
    .await?;
    let stored = secrets::insert(
        &state.db,
        NewSecretRequest {
            session: row.id,
            sealer: &sealer,
            repo: &request.repo,
            path: &request.path,
            format: &request.format,
            template: &request.template,
            fields: json!(fields),
            keys: json!(keys),
        },
    )
    .await
    .map_err(failure_message)?;
    state.hub.broadcast_secret_request(&stored.to_api());
    Ok(format!(
        "Asked (secret request {}). The user is shown a form for {} that seals to {} key(s) from {}. The sealed file \
         arrives later in your checkout, with a message; carry on with what doesn't depend on it. If it no longer \
         applies, `{WITHDRAW}` takes it back.",
        stored.id,
        request.path,
        keys.keys.len(),
        keys.source.description,
    ))
}

/// `withdraw_secret_request`.
pub async fn withdraw(
    state: &AppState,
    session: Uuid,
    arguments: &Value,
) -> Result<String, String> {
    let id = arguments["id"]
        .as_str()
        .and_then(|id| id.trim().parse().ok())
        .ok_or("give the request's id, as `request_secret` returned it")?;
    let reason = arguments["reason"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    if reason.is_empty() || reason.chars().count() > 500 {
        return Err(
            "give the `reason` it no longer applies, under 500 characters; the user sees it".into(),
        );
    }
    let row = secrets::close(&state.db, session, id, "withdrawn", reason)
        .await
        .map_err(failure_message)?
        .ok_or("no open secret request of yours has that id")?;
    state.hub.broadcast_secret_request(&row.to_api());
    Ok("Withdrawn: the form is closed for the user, with your reason.".into())
}

/// A session's secret requests, oldest first, closed ones included.
pub async fn list(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<sloppod_protocol::api::SecretRequest>>> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let rows = secrets::list(&state.db, id).await?;
    Ok(Json(rows.iter().map(SecretRequestRow::to_api).collect()))
}

#[derive(Deserialize)]
pub struct Sealed {
    /// The sealed file, as the browser's module made it: ciphertext, never a value.
    sealed: String,
}

/// The sealed result of the user's form: checked against the template and keys again, kept, and sent to the pod.
pub async fn seal(
    State(state): State<AppState>,
    User(user): User,
    Path((id, request)): Path<(Uuid, Uuid)>,
    Json(body): Json<Sealed>,
) -> ApiResult<Json<sloppod_protocol::api::SecretRequest>> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let row = secrets::get(&state.db, id, request)
        .await?
        .ok_or_else(not_found)?;
    if !row.is_open() {
        return Err(bad_request(format!("the request is {} already", row.state)));
    }
    verify(&state.sealers, &row, &body.sealed).map_err(bad_request)?;
    let row = secrets::seal(&state.db, id, request, &body.sealed)
        .await?
        .ok_or_else(|| bad_request("the request isn't open any more"))?;
    state.hub.broadcast_secret_request(&row.to_api());
    // A parked session has no pod to write it: woken, its pod gets the file once its agent is up.
    if !deliver(&state, id).await
        && session.phase() == sloppod_protocol::api::Phase::Parked
        && let Err(e) =
            crate::lifecycle::wake(&state, &session, "a secret it asked for was sealed").await
    {
        tracing::warn!(session = %id, error = %e, "waking a session for its sealed secret");
    }
    Ok(Json(row.to_api()))
}

/// Checks a sealed result against what the request promised, with the sealer that made it.
fn verify(sealers: &Sealers, row: &SecretRequestRow, sealed: &str) -> Result<(), String> {
    let sealer = sealers
        .get(&row.sealer)
        .ok_or_else(|| format!("the runtime has no sealer {}", row.sealer))?;
    let keys: SealingKeys =
        serde_json::from_value(row.keys.clone()).map_err(|e| ApiError::internal(e).message)?;
    sealer
        .verify(sealed, &request_of(row), &keys)
        .map_err(|e| e.0)
}

fn request_of(row: &SecretRequestRow) -> SealRequest {
    SealRequest {
        repo: row.repo.clone(),
        path: row.path.clone(),
        format: row.format.clone(),
        template: row.template.clone(),
    }
}

#[derive(Deserialize)]
pub struct Decline {
    #[serde(default)]
    reason: String,
}

/// The user declines a request; the agent hears why.
pub async fn decline(
    State(state): State<AppState>,
    User(user): User,
    Path((id, request)): Path<(Uuid, Uuid)>,
    Json(body): Json<Decline>,
) -> ApiResult<Json<sloppod_protocol::api::SecretRequest>> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let reason = body.reason.trim();
    if reason.chars().count() > 2000 {
        return Err(bad_request("keep the reason under 2000 characters"));
    }
    let row = secrets::close(&state.db, id, request, "declined", reason)
        .await?
        .ok_or_else(|| bad_request("the request isn't open"))?;
    state.hub.broadcast_secret_request(&row.to_api());
    let why = if reason.is_empty() {
        String::new()
    } else {
        format!(": {reason}")
    };
    state
        .hub
        .notify(
            id,
            format!(
                "sloppod: the user declined your secret request {} ({} in {}){why}",
                row.id, row.path, row.repo
            ),
        )
        .await;
    Ok(Json(row.to_api()))
}

/// Where the session's checkout of `repo` is: its own repository's, or one it cloned of another it can push to.
fn checkout_dir(session: &db::SessionRow, repo: &str) -> String {
    match &session.repo {
        Some(own) if sloppod_contracts::same_repo(own, repo) => crate::link::REPO_DIR.to_owned(),
        _ => format!("{}/{repo}", crate::link::REPOS_DIR),
    }
}

/// Asks the session's pod to write the sealed files it hasn't yet; says whether a pod was there to ask. One that
/// links later is asked then, once its agent is up.
pub async fn deliver(state: &AppState, session: Uuid) -> bool {
    let Some(agent) = state.hub.agent(session).await else {
        return false;
    };
    let (row, pending) = match (
        db::get_session(&state.db, session).await,
        secrets::undelivered(&state.db, session).await,
    ) {
        (Ok(Some(row)), Ok(pending)) => (row, pending),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(%session, error = %e, "reading the sealed files a session's pod hasn't written");
            return true;
        }
        (Ok(None), _) => return true,
    };
    for request in pending {
        let Some(sealed) = request.sealed else {
            continue;
        };
        if !agent.write_file(
            request.id,
            checkout_dir(&row, &request.repo),
            request.path,
            sealed,
        ) {
            tracing::info!(%session, "the session's pod can't take sealed files yet; they wait");
            break;
        }
    }
    true
}

/// What the agent is told once its pod wrote (or couldn't write) a sealed file. It names what the file holds, never a
/// value.
pub fn written_notice(row: &SecretRequestRow) -> String {
    if let Some(error) = &row.delivery_error {
        return format!(
            "sloppod: the user sealed the secret you asked for (secret request {}), but it couldn't be written at {} in \
             your checkout of {}: {error}. The sealed file is kept: fix that (clone the repository there, say) and it's \
             written again as your turn ends, and you're told.",
            row.id, row.path, row.repo
        );
    }
    let fields: Vec<String> = serde_json::from_value::<Vec<SecretField>>(row.fields.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.name)
        .collect();
    let keys: Option<SealingKeys> = serde_json::from_value(row.keys.clone()).ok();
    let (count, source) = keys
        .map(|k| (k.keys.len(), k.source.description))
        .unwrap_or_default();
    format!(
        "sloppod: the user sealed the secret you asked for (secret request {}): {} in your checkout of {} is written, \
         uncommitted, {}sealed with {} to {count} key(s) from {source}, holding {}. Commit and push it like any other \
         change. Anything in it changed afterwards, its public parts too, makes a file nothing can decrypt: that's a \
         new request.",
        row.id,
        row.path,
        row.repo,
        if row.replaced == Some(true) {
            "replacing the file that was there, "
        } else {
            ""
        },
        row.sealer,
        fields.join(", "),
    )
}

/// The pod says it wrote a sealed file, or why it couldn't. Written, the stored copy goes and the agent is told. Not,
/// the copy stays for the next try (as a turn ends, or the pod links again), and the agent is told the first time only,
/// so a try that fails again as each turn ends doesn't make a turn of its own.
pub async fn written(
    state: &AppState,
    session: Uuid,
    id: Uuid,
    replaced: bool,
    error: Option<String>,
) {
    let outcome = match &error {
        None => secrets::written(&state.db, session, id, replaced)
            .await
            .map(|row| row.map(|row| (row, true))),
        Some(error) => secrets::write_failed(&state.db, session, id, error).await,
    };
    let (row, tell) = match outcome {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%session, request = %id, error = %e, "recording a sealed file written");
            return;
        }
    };
    state.hub.broadcast_secret_request(&row.to_api());
    if tell {
        state.hub.notify(session, written_notice(&row)).await;
    }
}

#[cfg(test)]
#[path = "secrets_tests.rs"]
mod tests;
