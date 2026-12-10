//! Write access to another repository (ADR 3).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::capability;
use sloppod_contracts::{
    Error, Grant, Manifest, NAMED_BRANCHES, ProposalKind, Result, SessionContext, ToolSpec,
};
use sloppod_contracts::{SessionRole, find_repo};
use sqlx::PgPool;
use uuid::Uuid;

use super::{err, session_branch};
use crate::credentials::Credentials;
use crate::db;
use crate::github::names::{SESSION_BRANCHES, writable_repo_params};

/// Lets a session push to `repo`, unless it already can: its session branch, or with `branches` set to `named`, the
/// branches it names and a person grants (ADR 2, 2026-12-10). Returns whether the grant is new.
pub async fn grant_repo(
    db: &PgPool,
    session: &SessionContext,
    repo: &str,
    branches: Option<&str>,
) -> anyhow::Result<bool> {
    if session.writable_repo_for(repo).is_some() {
        return Ok(false);
    }
    let params = writable_repo_params(repo, session.session_id.parse()?, branches)
        .map_err(anyhow::Error::msg)?;
    let grant = Grant::new(capability::REPO, params);
    db::add_grant(db, session.session_id.parse()?, &grant).await?;
    Ok(true)
}

/// Lets a session push its branch to `repo` and act there with one of the owner's GitHub tokens (ADR 29).
pub async fn grant_repo_as(
    db: &PgPool,
    session: &SessionContext,
    repo: &str,
    token: &crate::credentials::CredentialRow,
    branches: Option<&str>,
) -> anyhow::Result<()> {
    grant_repo(db, session, repo, branches).await?;
    let credential = token.id.to_string();
    let login = token.config("login").unwrap_or_default();
    db::set_repo_credential(
        db,
        session.session_id.parse()?,
        repo,
        Some((&credential, login)),
    )
    .await?;
    Ok(())
}

/// What the agent needs to know to use a repository it now acts on as the user.
pub fn repo_granted_as(
    repo: &str,
    token: &crate::credentials::CredentialRow,
    session: Uuid,
    branches: Option<&str>,
) -> String {
    let login = token.config("login").unwrap_or_default();
    format!(
        "On {repo} you act as {login}, with their own GitHub token: git and GitHub's API go out in their name, and so \
         do your proposals there, so what you push and propose is attributed to them. {}",
        repo_granted(repo, session, branches)
    )
}

/// What the agent needs to know to use a repository it was just given.
pub fn repo_granted(repo: &str, session: Uuid, branches: Option<&str>) -> String {
    let clone = format!(
        "You can now push to {repo}. Clone it with `git clone https://github.com/{repo} {}/{repo}` if you haven't",
        crate::link::REPOS_DIR
    );
    if branches == Some(NAMED_BRANCHES) {
        return format!(
            "{clone}. You name your own branches there, and `sloppod/*` is never pushed to it: ask for each branch \
             with request_grant (`branch`, {{\"repo\": \"{repo}\", \"branch\"}}); once a person grants it, switch to \
             it and push with `git push origin HEAD:<branch>`."
        );
    }
    let branch = session_branch(session);
    format!(
        "{clone}, work on your session branch (`git switch -c {branch}`) and push with `git push origin HEAD:{branch}`; \
         only it and branches named after it (`{branch}-<name>`) can be pushed there."
    )
}

pub struct RepoAccess {
    db: PgPool,
    credentials: Arc<Credentials>,
}

impl RepoAccess {
    pub fn new(db: PgPool, credentials: Arc<Credentials>) -> Self {
        Self { db, credentials }
    }
}

#[async_trait]
impl ProposalKind for RepoAccess {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("github")
    }

    fn kind(&self) -> String {
        "sloppod.repo.grant".into()
    }

    fn target(&self, payload: &Value) -> Option<String> {
        payload["repo"].as_str().map(str::to_owned)
    }

    fn summary(&self, payload: &Value) -> String {
        format!(
            "write access to {}{}",
            payload["repo"].as_str().unwrap_or_default(),
            branches_said(payload)
        )
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        with_branches(payload, edits)
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "request_repository".into(),
            description: "Ask for write access to a GitHub repository, so you can push your session branch to it \
                          and propose pull requests from it. A human reviews the request; you're told when it's \
                          decided. Reading and cloning repositories doesn't need this."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "Repository as owner/name"},
                    "reason": {"type": "string", "description": "What you need it for, shown to the reviewer"},
                    "branches": BRANCHES_PARAM.clone(),
                },
                "required": ["repo", "reason"],
            }),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let wanted = arguments["repo"].as_str().unwrap_or_default().trim();
        if wanted.split('/').count() != 2 {
            return Err(Error::new("give the repository as owner/name"));
        }
        if session.writable_repo_for(wanted).is_some() {
            return Err(Error::new(format!(
                "this session can already push to {wanted}"
            )));
        }
        // A sub-session works where its parent can push, so the parent can integrate it (ADR 27).
        if let SessionRole::SubSession { .. } = session.role {
            return Err(Error::new(format!(
                "a sub-session can't get write access to another repository: {}",
                session.role.repo_advice().unwrap_or_default()
            )));
        }
        let repos = self
            .credentials
            .github(&session.owner)
            .await
            .map_err(err)?
            .repos()
            .await
            .map_err(err)?;
        let Some(repo) = find_repo(&repos, wanted).cloned() else {
            return Err(Error::new(format!(
                "sloppod's GitHub App isn't installed on {wanted}, so it can't be granted"
            )));
        };
        let session_id: Uuid = session.session_id.parse().map_err(err)?;
        let payload = json!({
            "repo": repo,
            "reason": arguments["reason"].as_str().unwrap_or_default(),
            "branch": session_branch(session_id),
        });
        with_branches(&payload, &arguments)
    }

    async fn detail(&self, _session: &SessionContext, _payload: &Value) -> Result<Value> {
        Ok(json!({}))
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        // Granted meanwhile, say by the user, it keeps the mode it has: one asked for differently is refused.
        let branches = effective_branches(session, repo, payload["branches"].as_str())?;
        grant_repo(&self.db, session, repo, branches)
            .await
            .map_err(err)?;
        let session_id: Uuid = session.session_id.parse().map_err(err)?;
        Ok(json!({"message": repo_granted(repo, session_id, branches)}))
    }
}

/// The `branches` a request for a repository takes (ADR 2, 2026-12-10), for its tool's schema.
pub static BRANCHES_PARAM: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({
        "type": "string",
        "enum": [SESSION_BRANCHES, NAMED_BRANCHES],
        "description": "`named` where no `sloppod/*` branch may appear; you then ask for each branch with request_grant (`branch`)"
    })
});

/// `payload` with its `branches`, always given, so whoever approves sees it and can change it: what `asked` names, or
/// what the payload has, or `session`. Its `branch`, the session branch it would push otherwise, stays for when it's
/// changed back.
pub fn with_branches(payload: &Value, asked: &Value) -> Result<Value> {
    let mut payload = payload.clone();
    let branches = match &asked["branches"] {
        Value::Null => payload["branches"]
            .as_str()
            .unwrap_or(SESSION_BRANCHES)
            .to_owned(),
        Value::String(branches) => branches.clone(),
        _ => return Err(Error::new("`branches` is \"session\" or \"named\"")),
    };
    writable_repo_params("o/r", Uuid::nil(), Some(&branches)).map_err(Error::new)?;
    payload["branches"] = json!(branches);
    Ok(payload)
}

/// How a request for a repository says where the session pushes, for whoever approves it.
pub fn branches_said(payload: &Value) -> &'static str {
    if payload["branches"] == NAMED_BRANCHES {
        ", naming its own branches (each granted by a person; no `sloppod/*`)"
    } else {
        ", pushing its session branch"
    }
}

/// The `branches` a grant of `repo` comes to: the one asked for, or where the session can push to it already, the one
/// it has. A grant held already keeps its way of naming branches, so asking for the other one is refused rather than
/// promised and not done (ADR 2, 2026-12-10).
pub fn effective_branches<'a>(
    session: &SessionContext,
    repo: &str,
    asked: Option<&'a str>,
) -> Result<Option<&'a str>> {
    if session.writable_repo_for(repo).is_none() {
        return Ok(asked);
    }
    let held = session.names_branches(repo);
    if asked.is_some_and(|asked| (asked == NAMED_BRANCHES) != held) {
        return Err(Error::new(format!(
            "this session can push to {repo} already, {}, and that stays as it is: `branches` is chosen only when a \
             repository is first granted",
            if held {
                "naming its own branches"
            } else {
                "on its session branch"
            }
        )));
    }
    Ok(Some(if held {
        NAMED_BRANCHES
    } else {
        SESSION_BRANCHES
    }))
}

#[cfg(test)]
mod branches_tests {
    use super::*;

    fn holding(params: Value) -> SessionContext {
        SessionContext {
            session_id: Uuid::nil().to_string(),
            owner: "dev".into(),
            grants: vec![Grant::new(capability::REPO, params)],
            role: Default::default(),
        }
    }

    #[test]
    fn a_held_grant_keeps_its_mode_and_the_approval_says_which() {
        let named = holding(json!({"repo": "o/r", "access": "rw", "branches": "named"}));
        // Asked for without a mode, it comes to the one held, and the payload says so.
        let effective = effective_branches(&named, "o/r", None).unwrap();
        assert_eq!(effective, Some(NAMED_BRANCHES));
        let payload =
            with_branches(&json!({"repo": "o/r"}), &json!({"branches": effective})).unwrap();
        assert_eq!(payload["branches"], NAMED_BRANCHES);
        assert!(branches_said(&payload).contains("naming its own branches"));
        // An approver's edit to the other mode is kept as given, and refused when it's carried out.
        let edited = with_branches(&payload, &json!({"branches": "session"})).unwrap();
        assert_eq!(edited["branches"], SESSION_BRANCHES);
        assert!(effective_branches(&named, "o/r", edited["branches"].as_str()).is_err());
        let session = holding(json!({"repo": "o/r", "access": "rw", "branch": "sloppod/00000000"}));
        assert_eq!(
            effective_branches(&session, "o/r", None).unwrap(),
            Some(SESSION_BRANCHES)
        );
        assert!(effective_branches(&session, "o/r", Some(NAMED_BRANCHES)).is_err());
        // Where it can't push yet, what's asked for stands; the default is `session`.
        assert_eq!(
            effective_branches(&session, "o/new", Some(NAMED_BRANCHES)).unwrap(),
            Some(NAMED_BRANCHES)
        );
        let fresh = with_branches(&json!({"repo": "o/new"}), &Value::Null).unwrap();
        assert_eq!(fresh["branches"], SESSION_BRANCHES);
        assert!(with_branches(&fresh, &json!({"branches": "other"})).is_err());
    }
}
