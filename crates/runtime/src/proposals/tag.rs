//! The agent's tag proposals (ADR 31): putting one of its owner's tags that carry instructions on its own session, or
//! taking one off, which changes what it's told, and creating a tag the owner doesn't have. `add_tag` and `remove_tag`
//! act at once for a tag that's only a label, and come here otherwise; the MCP server lists them itself.

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::{Error, Manifest, ProposalKind, Result, SessionContext, ToolSpec};
use sqlx::PgPool;
use uuid::Uuid;

use super::err;
use crate::tags;

const TAG_ADD: &str = "sloppod.session.tag";
const TAG_REMOVE: &str = "sloppod.session.untag";

pub struct SessionTag {
    db: PgPool,
    /// Puts the tag on (`add_tag`), or takes it off (`remove_tag`).
    on: bool,
}

impl SessionTag {
    pub fn adding(db: PgPool) -> Self {
        Self { db, on: true }
    }

    pub fn removing(db: PgPool) -> Self {
        Self { db, on: false }
    }
}

#[async_trait]
impl ProposalKind for SessionTag {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        if self.on { TAG_ADD } else { TAG_REMOVE }.into()
    }

    /// What the agent is told changes, so a person decides.
    fn standing_approvable(&self) -> bool {
        false
    }

    fn summary(&self, payload: &Value) -> String {
        let name = payload["name"].as_str().unwrap_or_default();
        if self.on {
            format!("tagging the session {name}")
        } else {
            format!("taking the tag {name} off the session")
        }
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: if self.on { "add_tag" } else { "remove_tag" }.into(),
            description: "Listed by the MCP server itself; it proposes this for a tag that carries instructions."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
            }),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let name = arguments["name"].as_str().unwrap_or_default();
        let tag = tags::agent_named(&self.db, &session.owner, name)
            .await
            .map_err(Error::new)?;
        // What the owner approves: the instructions as they are now. A later edit of them reaches the session anyway,
        // as it does every session the tag is on.
        Ok(json!({
            "tag": tag.id,
            "name": tag.name,
            "instructions": tag.instructions,
        }))
    }

    async fn detail(&self, _session: &SessionContext, _payload: &Value) -> Result<Value> {
        Ok(json!({}))
    }

    async fn execute(
        &self,
        session: &SessionContext,
        proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let tag: Uuid = payload["tag"]
            .as_str()
            .unwrap_or_default()
            .parse()
            .map_err(err)?;
        let id: Uuid = session.session_id.parse().map_err(err)?;
        let message = tags::set_on_session(&self.db, &session.owner, id, tag, self.on, proposal)
            .await
            .map_err(Error::new)?;
        let when = if self.on {
            "Its instructions reach you from your agent's next start."
        } else {
            "Its instructions stay with you until your agent's next start."
        };
        Ok(json!({"message": format!("{message} {when}")}))
    }
}

/// The internal tool `add_tag` proposes a new tag through; the MCP server doesn't list it.
pub const NEW_TAG_TOOL: &str = "add_tag.new";
const NEW_TAG: &str = "sloppod.tag.create";
/// As long as an issue's title, about: a line or two on why the session needs the tag.
const MAX_REASON: usize = 1000;

/// The agent asking for a tag its owner doesn't have, a name and nothing more, to be created and put on its session
/// (ADR 31). `add_tag` comes here for a name that matches none of the owner's tags.
pub struct NewTag {
    db: PgPool,
}

impl NewTag {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ProposalKind for NewTag {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        NEW_TAG.into()
    }

    fn summary(&self, payload: &Value) -> String {
        let name = payload["name"].as_str().unwrap_or_default();
        format!("creating the tag {name} and tagging the session with it")
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: NEW_TAG_TOOL.into(),
            description:
                "Listed by the MCP server itself as `add_tag`; it proposes this for a name the owner has no tag by."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "reason": {"type": "string"}},
                "required": ["name"],
            }),
        }
    }

    async fn prepare(&self, _session: &SessionContext, arguments: Value) -> Result<Value> {
        let name = tags::agent_new_name(arguments["name"].as_str().unwrap_or_default())
            .map_err(Error::new)?;
        let reason = arguments["reason"]
            .as_str()
            .map(str::trim)
            .filter(|r| !r.is_empty());
        if reason.is_some_and(|r| r.chars().count() > MAX_REASON) {
            return Err(Error::new(format!(
                "keep the reason under {MAX_REASON} characters"
            )));
        }
        // Only the name: rules and instructions are the owner's to give it.
        Ok(json!({"name": name, "reason": reason}))
    }

    async fn detail(&self, _session: &SessionContext, _payload: &Value) -> Result<Value> {
        Ok(json!({}))
    }

    async fn execute(
        &self,
        session: &SessionContext,
        proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let id: Uuid = session.session_id.parse().map_err(err)?;
        let name = payload["name"].as_str().unwrap_or_default();
        let message = tags::create_on_session(&self.db, &session.owner, id, name, proposal)
            .await
            .map_err(Error::new)?;
        Ok(json!({"message": message}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn session(id: Uuid) -> SessionContext {
        SessionContext {
            session_id: id.to_string(),
            owner: "dev".into(),
            role: Default::default(),
            grants: Vec::new(),
        }
    }

    async fn tags_of(db: &PgPool, id: Uuid) -> Vec<String> {
        let session = db::get_session(db, id).await.unwrap().unwrap().to_api();
        session.tags.into_iter().map(|t| t.name).collect()
    }

    /// The agent proposes only a name: whatever else it sends, the tag it gets has no rules or instructions.
    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_new_tag_is_only_a_name_and_is_made_on_approval(db: PgPool) {
        let id = sloppod_db::test_util::session(&db, "dev").await;
        let kind = NewTag::new(db.clone());
        let session = session(id);
        let payload = kind
            .prepare(
                &session,
                json!({"name": " photos ", "reason": " About Immich. ", "rules": ["a/*"], "instructions": "x"}),
            )
            .await
            .unwrap();
        assert_eq!(
            payload,
            json!({"name": "photos", "reason": "About Immich."})
        );
        assert_eq!(
            kind.summary(&payload),
            "creating the tag photos and tagging the session with it"
        );
        // Proposed, or rejected, nothing has changed.
        assert!(tags::list(&db, "dev").await.unwrap().is_empty());

        let done = kind
            .execute(&session, Uuid::now_v7(), &payload)
            .await
            .unwrap();
        assert!(done["message"].as_str().unwrap().contains("created"));
        assert_eq!(tags_of(&db, id).await, ["photos"]);
        let tag = &tags::list(&db, "dev").await.unwrap()[0];
        assert!(tag.rules.is_empty());
        assert_eq!(tag.instructions, None);

        assert!(kind.prepare(&session, json!({"name": "  "})).await.is_err());
        let long = "x".repeat(MAX_REASON + 1);
        assert!(
            kind.prepare(&session, json!({"name": "a", "reason": long}))
                .await
                .is_err()
        );
    }
}
