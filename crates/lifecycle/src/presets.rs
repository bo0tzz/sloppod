//! Session presets: an owner's saved ways to start a session (`docs/api.md`, "Presets"). A preset fills the
//! new-session page; it grants nothing until the owner starts a session from it, and what it holds is checked here as
//! a session's start would check it, so one that couldn't start is refused when it's saved.

use chrono::Utc;
use sloppod_db::presets::{self as records, NameTaken, NotAdded};
use sloppod_protocol::api::{Preset, PresetChange, StartingGrant};
use uuid::Uuid;

use crate::AppState;

pub const MAX_NAME: usize = 80;
/// The first message's template, as a user's own instructions are bounded.
pub const MAX_TEMPLATE: usize = 32 * 1024;
pub const MAX_PRESETS: i64 = 50;
pub const MAX_TAGS: usize = 20;
/// Where a deep link's text goes in the template.
pub const TEXT: &str = "{text}";
/// The agent a session started from a preset runs, as one started from the new-session page does.
const AGENT: &str = "claude-code";

#[derive(Debug)]
pub enum PresetError {
    NotFound,
    Invalid(String),
    Conflict(String),
    Failed(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for PresetError {
    fn from(e: E) -> Self {
        PresetError::Failed(e.into())
    }
}

pub type PresetResult<T> = Result<T, PresetError>;

impl From<PresetError> for sloppod_base::api_error::ApiError {
    fn from(e: PresetError) -> Self {
        use sloppod_base::api_error::ApiError;
        match e {
            PresetError::NotFound => sloppod_base::api_error::not_found(),
            PresetError::Invalid(why) => ApiError::invalid(why),
            PresetError::Conflict(why) => ApiError::conflict(why),
            PresetError::Failed(e) => ApiError::from(e),
        }
    }
}

pub fn to_api(preset: &records::Preset) -> Preset {
    Preset {
        id: preset.id,
        name: preset.name.clone(),
        model: preset.model.clone(),
        grants: serde_json::from_value(preset.grants.clone()).unwrap_or_default(),
        tags: preset.tags.clone(),
        template: preset.template.clone(),
        created_at: preset.created_at.to_rfc3339(),
        updated_at: preset.updated_at.to_rfc3339(),
    }
}

/// A preset's fields, trimmed and checked: its model is one the default agent runs on, its grants a starting set a
/// session could start with, and its tags names a tag can have.
pub async fn checked(
    state: &AppState,
    owner: &str,
    change: PresetChange,
) -> PresetResult<PresetChange> {
    let change = shaped(change).map_err(PresetError::Invalid)?;
    let Some(adapter) = state.agents.get(AGENT) else {
        return Err(PresetError::Invalid(format!(
            "there's no agent called {AGENT}"
        )));
    };
    // An endpoint's model is kept by its id, as the model list names it, so the preset doesn't move to the agent's own
    // provider if the endpoint goes.
    let model = match crate::endpoint::chosen(
        &state.providers,
        owner,
        adapter.as_ref(),
        change.model.as_deref(),
    )
    .await?
    {
        Ok(model) => model,
        Err(why) => return Err(PresetError::Invalid(why)),
    };
    if let Err(why) =
        crate::starting::from_grants(state, owner, &change.grants, Uuid::nil()).await?
    {
        return Err(PresetError::Invalid(why));
    }
    Ok(PresetChange { model, ..change })
}

/// What can be checked of a preset without the owner's accounts and grants: its name, first message and tags.
fn shaped(change: PresetChange) -> Result<PresetChange, String> {
    let name = change.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(format!(
            "a preset's name is 1 to {MAX_NAME} characters, without control characters"
        ));
    }
    let template = change.template.trim().to_owned();
    if template.len() > MAX_TEMPLATE {
        return Err(format!(
            "a preset's first message is at most {} KiB",
            MAX_TEMPLATE / 1024
        ));
    }
    let mut tags: Vec<String> = Vec::new();
    for tag in &change.tags {
        let tag = sloppod_db::tags::check_name(tag).map_err(|e| match e {
            sloppod_db::tags::TagError::Invalid(why) => why,
            e => format!("{e:?}"),
        })?;
        // The forms that edit a preset take its tags separated by commas.
        if tag.contains(',') {
            return Err(format!("a preset's tag has no comma: {tag}"));
        }
        if !tags.iter().any(|t| t.to_lowercase() == tag.to_lowercase()) {
            tags.push(tag.to_owned());
        }
    }
    if tags.len() > MAX_TAGS {
        return Err(format!("a preset has at most {MAX_TAGS} tags"));
    }
    Ok(PresetChange {
        name,
        model: trimmed(change.model),
        // Kept as the start checks them, which is how the new-session page reads them back.
        grants: change
            .grants
            .into_iter()
            .map(|g| StartingGrant {
                capability: g.capability.trim().to_owned(),
                params: g.params,
                credential: trimmed(g.credential),
            })
            .collect(),
        tags,
        template,
    })
}

fn trimmed(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn record(owner: &str, id: Uuid, change: PresetChange) -> anyhow::Result<records::Preset> {
    let now = Utc::now();
    Ok(records::Preset {
        id,
        owner: owner.to_owned(),
        name: change.name,
        model: change.model,
        grants: serde_json::to_value::<&[StartingGrant]>(&change.grants)?,
        tags: change.tags,
        template: change.template,
        created_at: now,
        updated_at: now,
    })
}

fn name_taken(name: &str) -> PresetError {
    PresetError::Conflict(format!("you have a preset called {name}"))
}

pub async fn add(state: &AppState, owner: &str, change: PresetChange) -> PresetResult<Preset> {
    let change = checked(state, owner, change).await?;
    let name = change.name.clone();
    let preset = record(owner, Uuid::now_v7(), change)?;
    match records::add(&state.db, &preset, MAX_PRESETS).await? {
        Ok(()) => Ok(to_api(&preset)),
        Err(NotAdded::NameTaken) => Err(name_taken(&name)),
        Err(NotAdded::Full) => Err(PresetError::Invalid(format!(
            "you can have at most {MAX_PRESETS} presets"
        ))),
    }
}

pub async fn replace(
    state: &AppState,
    owner: &str,
    id: Uuid,
    change: PresetChange,
) -> PresetResult<Preset> {
    if records::get(&state.db, owner, id).await?.is_none() {
        return Err(PresetError::NotFound);
    }
    let change = checked(state, owner, change).await?;
    let name = change.name.clone();
    match records::replace(&state.db, &record(owner, id, change)?).await? {
        Ok(Some(saved)) => Ok(to_api(&saved)),
        Ok(None) => Err(PresetError::NotFound),
        Err(NameTaken) => Err(name_taken(&name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(name: &str) -> PresetChange {
        PresetChange {
            name: name.into(),
            model: Some(" claude-opus ".into()),
            grants: vec![StartingGrant {
                capability: " repo ".into(),
                params: serde_json::json!({"repo": "bo0tzz/sloppod"}),
                credential: Some(" tok ".into()),
            }],
            tags: vec!["immich".into(), " Immich ".into(), "triage".into()],
            template: "  Triage {text}\n".into(),
        }
    }

    #[test]
    fn a_preset_is_trimmed_and_its_tags_kept_once() {
        let shaped = shaped(change(" Triage ")).unwrap();
        assert_eq!(shaped.name, "Triage");
        assert_eq!(shaped.model.as_deref(), Some("claude-opus"));
        assert_eq!(shaped.tags, ["immich", "triage"]);
        assert_eq!(shaped.template, "Triage {text}");
        assert_eq!(shaped.grants[0].capability, "repo");
        assert_eq!(shaped.grants[0].credential.as_deref(), Some("tok"));
    }

    #[test]
    fn a_preset_that_breaks_a_rule_is_refused() {
        assert!(shaped(change("  ")).is_err());
        assert!(shaped(change(&"x".repeat(MAX_NAME + 1))).is_err());
        assert!(shaped(change("a\nb")).is_err());
        let long = PresetChange {
            template: "x".repeat(MAX_TEMPLATE + 1),
            ..change("long")
        };
        assert!(shaped(long).is_err());
        let tagged = PresetChange {
            tags: (0..=MAX_TAGS).map(|i| format!("t{i}")).collect(),
            ..change("tagged")
        };
        assert!(shaped(tagged).is_err());
        let blank_tag = PresetChange {
            tags: vec![" ".into()],
            ..change("blank")
        };
        assert!(shaped(blank_tag).is_err());
        let comma = PresetChange {
            tags: vec!["ops, west".into()],
            ..change("comma")
        };
        assert!(shaped(comma).is_err());
    }
}
