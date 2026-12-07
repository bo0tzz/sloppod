//! The agent putting one of its owner's tags that carry instructions on its own session, or taking one off (ADR 31):
//! that changes what it's told, so it's the owner's to approve. `add_tag` and `remove_tag` act at once for a tag that's
//! only a label, and come here otherwise; the MCP server lists them itself.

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
