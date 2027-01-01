//! A session's proposal of a skill for its owner (ADR 3, ADR 23's skills): one it wrote, or a directory of a GitHub
//! repository pinned to a commit when it's proposed. Validated as Settings validates one, so a skill the spec refuses
//! is refused at once, and carried out as the owner's own save: a new skill, or an update of theirs of that name.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::forge::is_hosted;
use sloppod_contracts::{
    Error, Manifest, ProposalKind, Result, SessionContext, Skill, SkillFile, ToolSpec,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::err;
use crate::credentials::Credentials;
use crate::skills::{self, ApiFile, GitSource, SkillError, Stored};

pub const SKILL: &str = "sloppod.skill.save";

/// The most a skill written into the proposal may be: its files travel in the payload, which every list of proposals
/// carries. A larger one goes through a repository.
const MAX_INLINE_BYTES: usize = 1 << 20;

pub struct ProposeSkill {
    db: PgPool,
    credentials: Arc<Credentials>,
}

impl ProposeSkill {
    pub fn new(db: PgPool, credentials: Arc<Credentials>) -> Self {
        Self { db, credentials }
    }

    async fn fetch(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        reference: &str,
    ) -> Result<(GitSource, Skill)> {
        let source = if is_hosted(repo.trim()) {
            skills::source(&self.credentials, owner, repo)
                .await
                .map_err(refused)?
        } else {
            skills::Source::GitHub(self.credentials.github(owner).await.map_err(|e| {
                tracing::info!(%owner, error = %e, "no GitHub client to fetch a proposed skill with");
                Error::new("fetching a skill from GitHub needs the user's GitHub App, which they haven't set up")
            })?)
        };
        skills::fetch(&source, repo, path, reference)
            .await
            .map_err(refused)
    }

    /// The skill a payload proposes: its files as written, or fetched again at the pinned commit.
    async fn skill(&self, owner: &str, payload: &Value) -> Result<(Skill, Option<GitSource>)> {
        if let Some(git) = payload.get("git").filter(|g| !g.is_null()) {
            let git: GitSource = serde_json::from_value(git.clone()).map_err(err)?;
            let (source, skill) = self.fetch(owner, &git.repo, &git.path, &git.commit).await?;
            if !source.commit.eq_ignore_ascii_case(&git.commit) {
                return Err(Error::new(format!(
                    "{} has no commit {} any more",
                    git.repo, git.commit
                )));
            }
            return Ok((skill, Some(source)));
        }
        let files: Vec<ApiFile> =
            serde_json::from_value(payload["contents"].clone()).map_err(err)?;
        Ok((inline(files)?, None))
    }

    /// The owner's skill named `name`, if they have one.
    async fn named(&self, owner: &str, name: &str) -> Result<Option<Stored>> {
        Ok(skills::stored(&self.db, owner, None)
            .await
            .map_err(err)?
            .into_iter()
            .find(|s| s.skill.name == name))
    }
}

/// A refusal in the words the skill's rules give it.
fn refused(e: SkillError) -> Error {
    match e {
        SkillError::NotFound => Error::new("there's no such skill"),
        SkillError::Invalid(why) | SkillError::Conflict(why) => Error::new(why),
        SkillError::Failed(e) => err(e),
    }
}

/// A skill from files written into the proposal, validated by the spec's rules.
fn inline(files: Vec<ApiFile>) -> Result<Skill> {
    let files = files
        .into_iter()
        .map(ApiFile::into_file)
        .collect::<std::result::Result<Vec<SkillFile>, _>>()
        .map_err(refused)?;
    let size: usize = files.iter().map(|f| f.content.len()).sum();
    if size > MAX_INLINE_BYTES {
        return Err(Error::new(format!(
            "a skill written into the proposal is at most {} MiB; push a larger one to a repository and propose it \
             from there with `git`",
            MAX_INLINE_BYTES >> 20
        )));
    }
    skills::validate(files, None).map_err(refused)
}

fn same(stored: &Stored, skill: &Skill, git: Option<&GitSource>) -> bool {
    stored.skill.files == skill.files && stored.git.as_ref() == git
}

#[async_trait]
impl ProposalKind for ProposeSkill {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        SKILL.into()
    }

    fn summary(&self, payload: &Value) -> String {
        let name = payload["name"].as_str().unwrap_or_default();
        if payload["replaces"].is_string() {
            format!("update of the skill {name}")
        } else {
            format!("skill {name}")
        }
    }

    /// Its scripts run in every one of the owner's pods, so a person approves each one.
    fn standing_approvable(&self) -> bool {
        false
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "propose_skill".into(),
            description: "Propose a skill for the user to add to their skills, which every one of their work \
                          sessions gets (in the Agent Skills format: a SKILL.md whose YAML frontmatter has its `name` \
                          and `description`, and any files it refers to). Give its files with `files`, as text, or \
                          a directory of a GitHub repository with `git` (e.g. one you pushed to your session branch), \
                          which is pinned to the commit `ref` names now. One with the name of a skill the user has \
                          proposes an update of it, shown to them as a diff. It's checked by the spec's rules when \
                          proposed, and a person approves it, since its scripts run in all their sessions; it \
                          reaches a session at its agent's next start."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "files": {
                        "type": "array",
                        "description": "The skill's files, SKILL.md among them; at most 1 MiB together",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string", "description": "Its path in the skill's directory, e.g. SKILL.md or scripts/run.sh"},
                                "content": {"type": "string"},
                                "executable": {"type": "boolean", "default": false},
                            },
                            "required": ["path", "content"],
                        },
                    },
                    "git": {
                        "type": "object",
                        "description": "A directory of a GitHub repository instead of `files`; it's named after the skill",
                        "properties": {
                            "repo": {"type": "string", "description": "owner/name"},
                            "path": {"type": "string", "description": "The directory, empty for the repository's root"},
                            "ref": {"type": "string", "description": "A branch, tag or commit; the default branch when empty"},
                        },
                        "required": ["repo"],
                    },
                    "reason": {"type": "string", "description": "What it's for and why the user would want it, shown to them"},
                },
                "required": ["reason"],
            }),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let (skill, git, contents) = match (arguments.get("files"), arguments.get("git")) {
            (Some(files), None) => {
                let files: Vec<ApiFile> = serde_json::from_value(files.clone()).map_err(|e| {
                    Error::new(format!(
                        "`files` is a list of {{path, content, executable?}}: {e}"
                    ))
                })?;
                let skill = inline(files)?;
                let contents: Vec<ApiFile> = skill
                    .files
                    .iter()
                    .cloned()
                    .map(ApiFile::from_file)
                    .collect();
                (skill, None, Some(contents))
            }
            (None, Some(git)) => {
                let text = |key: &str| git[key].as_str().unwrap_or_default();
                let (source, skill) = self
                    .fetch(&session.owner, text("repo"), text("path"), text("ref"))
                    .await?;
                (skill, Some(source), None)
            }
            _ => return Err(Error::new("give the skill as either `files` or `git`")),
        };
        let current = self.named(&session.owner, &skill.name).await?;
        if let Some(current) = &current
            && same(current, &skill, git.as_ref())
        {
            return Err(Error::new(format!(
                "the user's skill {} is already this",
                skill.name
            )));
        }
        Ok(json!({
            "name": skill.name,
            "description": skill.description,
            "reason": arguments["reason"].as_str().unwrap_or_default(),
            "git": git,
            "files": skills::file_infos(&skill.files),
            "contents": contents,
            "replaces": current.map(|c| c.id),
        }))
    }

    fn proposed_note(&self, payload: &Value) -> Option<String> {
        payload["replaces"].is_string().then(|| {
            format!(
                "The user has a skill named {} already, so this proposes an update of it.",
                payload["name"].as_str().unwrap_or_default()
            )
        })
    }

    /// What it changes from the owner's skill of its name as it is now, or every file as added for a new one.
    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value> {
        let (skill, _) = self.skill(&session.owner, payload).await?;
        let current = self.named(&session.owner, &skill.name).await?;
        let before = current.as_ref().map_or(&[][..], |c| &c.skill.files[..]);
        Ok(json!({
            "changes": skills::diff(before, &skill.files),
            "existing": current.map(|c| json!({"id": c.id, "git": c.git})),
        }))
    }

    async fn execute(
        &self,
        session: &SessionContext,
        proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let owner = &session.owner;
        let saved = |id: Uuid| {
            json!({
                "id": id,
                "message": format!(
                    "The user has the skill {} now; sessions get it at their agent's next start.",
                    payload["name"].as_str().unwrap_or_default()
                ),
            })
        };
        // Carried out again after a restart, it finds its receipt and leaves the skill as the owner has it since.
        if let Some(id) = skills::saved_by(&self.db, proposal).await.map_err(err)? {
            return Ok(saved(id));
        }
        let (skill, git) = self.skill(owner, payload).await?;
        let replaces: Option<Uuid> = payload["replaces"].as_str().and_then(|id| id.parse().ok());
        let current = self.named(owner, &skill.name).await?;
        let id = match (replaces, &current) {
            (Some(id), Some(current)) if current.id == id => Some(id),
            (Some(_), _) => {
                return Err(Error::new(format!(
                    "the user's skill {} that this updates was deleted or renamed since it was proposed; propose it \
                     again",
                    skill.name
                )));
            }
            (None, Some(_)) => {
                return Err(Error::new(format!(
                    "the user has added a skill named {} since this was proposed; propose it again to update theirs",
                    skill.name
                )));
            }
            (None, None) => None,
        };
        let (id, _) = skills::save_for(&self.db, owner, id, &skill, git.as_ref(), Some(proposal))
            .await
            .map_err(refused)?;
        Ok(saved(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    async fn kind(db: &PgPool) -> ProposeSkill {
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 32]);
        let credentials =
            Credentials::new(db.clone(), crate::vault::Vault::from_base64(&key).unwrap())
                .await
                .unwrap();
        ProposeSkill::new(db.clone(), Arc::new(credentials))
    }

    fn session() -> SessionContext {
        SessionContext {
            session_id: Uuid::nil().to_string(),
            owner: "dev".into(),
            role: Default::default(),
            grants: Vec::new(),
        }
    }

    fn written(description: &str, script: &str) -> Value {
        json!({
            "reason": "for releases",
            "files": [
                {"path": "SKILL.md", "content": format!("---\nname: release\ndescription: {description}\n---\nRun it.\n")},
                {"path": "scripts/run.sh", "content": script, "executable": true},
            ],
        })
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_proposed_skill_becomes_the_owner_s_and_a_later_one_updates_it(db: PgPool) {
        let kind = kind(&db).await;
        let session = session();
        let payload = kind
            .prepare(&session, written("Cuts a release.", "echo 1\n"))
            .await
            .unwrap();
        assert_eq!(payload["name"], "release");
        assert!(payload["replaces"].is_null());
        assert_eq!(kind.summary(&payload), "skill release");
        let detail = kind.detail(&session, &payload).await.unwrap();
        assert_eq!(detail["changes"].as_array().unwrap().len(), 2);
        assert!(detail["existing"].is_null());

        let first = Uuid::now_v7();
        let done = kind.execute(&session, first, &payload).await.unwrap();
        // Carried out again, as after a restart, it finds itself saved.
        let again = kind.execute(&session, first, &payload).await.unwrap();
        assert_eq!(done["id"], again["id"]);
        let stored = skills::stored(&db, "dev", None).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert!(stored[0].skill.files[1].executable);

        let same = kind
            .prepare(&session, written("Cuts a release.", "echo 1\n"))
            .await
            .unwrap_err();
        assert!(same.0.contains("already this"), "{}", same.0);

        let update = kind
            .prepare(&session, written("Cuts a release.", "echo 2\n"))
            .await
            .unwrap();
        assert_eq!(update["replaces"], done["id"]);
        assert_eq!(kind.summary(&update), "update of the skill release");
        let detail = kind.detail(&session, &update).await.unwrap();
        let changes = detail["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["path"], "scripts/run.sh");
        assert_eq!(detail["existing"]["id"], done["id"]);
        kind.execute(&session, Uuid::now_v7(), &update)
            .await
            .unwrap();
        let stored = skills::stored(&db, "dev", None).await.unwrap();
        assert_eq!(stored[0].skill.files[1].content, b"echo 2\n");
        // Carried out again later, as after a restart before its outcome was recorded, it leaves the skill as the
        // owner has it since: a later version, or none.
        let older = Uuid::now_v7();
        let payload = kind
            .prepare(&session, written("Cuts a release.", "echo 3\n"))
            .await
            .unwrap();
        kind.execute(&session, older, &payload).await.unwrap();
        let later = inline(
            serde_json::from_value(written("Cuts a release.", "echo 4\n")["files"].clone())
                .unwrap(),
        )
        .unwrap();
        let id = skills::save(&db, "dev", Some(stored[0].id), &later, None)
            .await
            .unwrap();
        kind.execute(&session, older, &payload).await.unwrap();
        let stored = skills::stored(&db, "dev", None).await.unwrap();
        assert_eq!(stored[0].skill.files[1].content, b"echo 4\n");
        skills::delete(&db, "dev", id).await.unwrap();
        kind.execute(&session, older, &payload).await.unwrap();
        assert!(skills::stored(&db, "dev", None).await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_name_taken_or_a_skill_deleted_since_it_was_proposed_fails_it(db: PgPool) {
        let kind = kind(&db).await;
        let session = session();
        let new = kind
            .prepare(&session, written("Cuts a release.", "echo 1\n"))
            .await
            .unwrap();
        let theirs = inline(
            serde_json::from_value(written("Theirs.", "echo 0\n")["files"].clone()).unwrap(),
        )
        .unwrap();
        let id = skills::save(&db, "dev", None, &theirs, None).await.unwrap();
        let failed = kind
            .execute(&session, Uuid::now_v7(), &new)
            .await
            .unwrap_err();
        assert!(
            failed.0.contains("has added a skill named release"),
            "{}",
            failed.0
        );

        let update = kind
            .prepare(&session, written("Cuts a release.", "echo 1\n"))
            .await
            .unwrap();
        skills::delete(&db, "dev", id).await.unwrap();
        let failed = kind
            .execute(&session, Uuid::now_v7(), &update)
            .await
            .unwrap_err();
        assert!(failed.0.contains("deleted or renamed"), "{}", failed.0);
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_skill_the_spec_refuses_is_refused_when_proposed(db: PgPool) {
        let kind = kind(&db).await;
        let session = session();
        let bad = json!({"reason": "r", "files": [{"path": "SKILL.md", "content": "---\nname: Release\ndescription: d\n---\n"}]});
        let refused = kind.prepare(&session, bad).await.unwrap_err();
        assert!(refused.0.contains("isn't a skill name"), "{}", refused.0);

        let large = "x".repeat(MAX_INLINE_BYTES);
        let refused = kind
            .prepare(&session, written("Big.", &large))
            .await
            .unwrap_err();
        assert!(refused.0.contains("at most 1 MiB"), "{}", refused.0);

        let both = json!({"reason": "r", "files": [], "git": {"repo": "a/b"}});
        let refused = kind.prepare(&session, both).await.unwrap_err();
        assert!(refused.0.contains("either"), "{}", refused.0);
    }
}
