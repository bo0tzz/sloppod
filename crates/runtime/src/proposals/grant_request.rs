//! A session's request for a capability it lacks (ADR 2's grant requests, ADR 3): whatever its owner could grant it
//! from its grants list, checked the same way, and granted as asked once approved.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sloppod_contracts::{
    Error, Grant, Manifest, ProposalKind, Result, SessionContext, ToolSpec, capability,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::err;
use crate::db;
use crate::grants::{self, Giving, Refusal};

pub const GRANT_REQUEST: &str = "sloppod.grant.request";

pub struct GrantRequest {
    db: PgPool,
}

impl GrantRequest {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }

    /// The grant a request asks for, checked against the session as it is now.
    async fn giving(
        &self,
        session: &SessionContext,
        capability: &str,
        params: &Value,
    ) -> Result<Giving> {
        match grants::to_give(&self.db, &session.owner, session, capability, params, None)
            .await
            .map_err(err)?
        {
            Ok(giving) => Ok(giving),
            Err(Refusal::NotGrantable(_)) => Err(Error::new(format!(
                "there's no capability called {capability} to ask for; `list_grants` says what you can ask for"
            ))),
            Err(Refusal::Invalid(why)) => Err(Error::new(why)),
            Err(Refusal::Held(why)) => Err(Error::new(why)),
        }
    }
}

/// When a request's grant runs out, if it does.
fn expires_at(payload: &Value) -> Option<DateTime<Utc>> {
    payload["expires_at"]
        .as_str()
        .and_then(|at| at.parse().ok())
}

#[async_trait]
impl ProposalKind for GrantRequest {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        GRANT_REQUEST.into()
    }

    /// The capability, so a standing approval naming it covers requests for it and nothing else.
    fn target(&self, payload: &Value) -> Option<String> {
        payload["capability"].as_str().map(str::to_owned)
    }

    /// A standing approval names the capability it approves: none covers every capability there is.
    fn standing_target(&self, target: Option<&str>) -> Result<()> {
        match target {
            None => Err(Error::new(
                "a standing approval of grant requests names the capability it approves as its target",
            )),
            Some(_) => Ok(()),
        }
    }

    fn summary(&self, payload: &Value) -> String {
        let capability = payload["capability"].as_str().unwrap_or_default();
        let on = match (
            payload["params"]["name"].as_str(),
            payload["params"]["level"].as_str(),
        ) {
            (Some(graph), Some(level)) => format!(" on {graph} at {level}"),
            _ => String::new(),
        };
        let until = match expires_at(payload) {
            Some(at) => format!(" until {}", at.format("%Y-%m-%d %H:%M UTC")),
            None => String::new(),
        };
        format!("the grant of {capability}{on}{until}")
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "request_grant".into(),
            description: "Ask for a capability this session lacks, e.g. `packages` when a package registry's host \
                          doesn't resolve (a host that doesn't resolve is blocked). `list_grants` lists what you \
                          can ask for. A human reviews the request; you're told when it's decided, and once granted \
                          it works at once. For write access to a repository, use `request_repository`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "capability": {"type": "string", "description": "The capability's name, as `list_grants` gives it"},
                    "params": {
                        "type": "object",
                        "description": "What the capability needs: for `work`, `{\"graph\": id, \"level\": \"read\" | \"track\" | \"plan\"}`",
                    },
                    "reason": {"type": "string", "description": "What you need it for, shown to the reviewer"},
                    "expires_in": {
                        "type": "number",
                        "description": "Hours until it runs out, from now; leave out for as long as the session runs",
                    },
                },
                "required": ["capability", "reason"],
            }),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let wanted = arguments["capability"].as_str().unwrap_or_default().trim();
        match wanted {
            "" => return Err(Error::new("name the `capability` you need")),
            capability::REPO => {
                return Err(Error::new(
                    "repositories aren't asked for with request_grant: use `request_repository` for write access \
                     to one; reading public repositories needs only `github`",
                ));
            }
            capability::MODEL | capability::ENDPOINT => {
                return Err(Error::new(format!(
                    "{wanted} follows the session's model, which the user chooses; it can't be asked for"
                )));
            }
            other
                if crate::capabilities::builtin(other).is_some() && !grants::requestable(other) =>
            {
                return Err(Error::new(format!("{other} can't be asked for")));
            }
            _ => {}
        }
        let params = match &arguments["params"] {
            Value::Null => json!({}),
            Value::Object(fields) if fields.contains_key("offered") => {
                return Err(Error::new(
                    "a server a source offers is added by the user; ask for one of theirs by name",
                ));
            }
            params @ Value::Object(_) => params.clone(),
            _ => return Err(Error::new("`params` is an object")),
        };
        let giving = self.giving(session, wanted, &params).await?;
        let expires_at = match &arguments["expires_in"] {
            Value::Null => None,
            hours => match hours.as_f64() {
                Some(hours) if hours > 0.0 && hours <= 24.0 * 365.0 => {
                    Some(Utc::now() + chrono::Duration::seconds((hours * 3600.0) as i64))
                }
                _ => {
                    return Err(Error::new(
                        "`expires_in` is a number of hours, more than none",
                    ));
                }
            },
        };
        Ok(json!({
            "capability": giving.grant.capability,
            "params": giving.grant.params,
            "description": grants::describe(&giving.grant),
            "reason": arguments["reason"].as_str().unwrap_or_default(),
            "expires_at": expires_at.map(|at| at.to_rfc3339()),
        }))
    }

    async fn detail(&self, _session: &SessionContext, _payload: &Value) -> Result<Value> {
        Ok(json!({}))
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        let mut edited = payload.clone();
        let Some(fields) = edits.as_object() else {
            return Ok(edited);
        };
        for (name, value) in fields {
            match (name.as_str(), value) {
                ("expires_at", Value::Null) => edited["expires_at"] = Value::Null,
                ("expires_at", Value::String(at)) => {
                    let at: DateTime<Utc> = at.parse().map_err(|_| {
                        Error::new("`expires_at` is an RFC 3339 time, or null for none")
                    })?;
                    if at <= Utc::now() {
                        return Err(Error::new("`expires_at` is in the past"));
                    }
                    edited["expires_at"] = json!(at.to_rfc3339());
                }
                ("expires_at", _) => {
                    return Err(Error::new(
                        "`expires_at` is an RFC 3339 time, or null for none",
                    ));
                }
                _ => {
                    return Err(Error::new(
                        "the only edit a grant request takes is `expires_at`",
                    ));
                }
            }
        }
        Ok(edited)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        // Carried out again after a restart before its outcome was recorded: the grant it made says so.
        let marker = proposal.to_string();
        if let Some(made) = session
            .grants
            .iter()
            .find(|g| g.param(PROPOSAL) == Some(marker.as_str()))
        {
            return Ok(granted(made, expires_at(payload)));
        }
        let capability = payload["capability"].as_str().unwrap_or_default();
        let expires_at = expires_at(payload);
        if expires_at.is_some_and(|at| at <= Utc::now()) {
            return Err(Error::new("it was to run out before it was approved"));
        }
        // Checked again: the session may have been granted it meanwhile, or the definition removed.
        let mut giving = self.giving(session, capability, &payload["params"]).await?;
        giving.grant.params[PROPOSAL] = json!(marker);
        let id: Uuid = session.session_id.parse().map_err(err)?;
        if giving.raises {
            db::replace_work_grant(&self.db, id, &giving.grant, expires_at)
                .await
                .map_err(err)?;
        } else {
            db::grant(&self.db, id, &giving.grant, expires_at)
                .await
                .map_err(err)?;
        }
        Ok(granted(&giving.grant, expires_at))
    }
}

/// The param a grant made by a request names it by, so carrying the request out again finds it made.
const PROPOSAL: &str = "proposal";

/// A carried-out request's result: what the session now has, for its agent, and that its grants changed.
fn granted(grant: &Grant, expires_at: Option<DateTime<Utc>>) -> Value {
    let until = match expires_at {
        Some(at) => format!(" It runs out at {}.", at.to_rfc3339()),
        None => String::new(),
    };
    json!({
        "message": format!("This session now has {}{until}", grants::granted(grant)),
        "grants_changed": true,
    })
}
